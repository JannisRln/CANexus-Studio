//! Traversal kernel: preorder DFS over virtual signals with an incremental
//! path buffer, sound subtree pruning, bounded top-K and parallel units.

use super::{Access, Key, Prepared, ScoreInput, SearchOptions, SearchStats};
use crate::annotations::{bit, Annotation};
use crate::index::{
    nav::{ordinals, push_decimal},
    SignalIndex, FLAG_ADDRESS, FLAG_EXPANDABLE, FLAG_KEY, FLAG_LOCAL, FLAG_READ_ONLY, FLAG_SCALAR,
    NONE,
};
use crate::mask::{self, admits};
use crate::matcher::{Fields, Hit};
use crate::{EngineError, Result};
use std::collections::BinaryHeap;
use std::fmt::Write as _;

const POLL: u32 = 256;

/// Templates and description-only entries with at least one match.
#[derive(Clone, Debug, Default)]
pub(crate) struct Matched {
    pub(crate) templates: Vec<u32>,
    pub(crate) descriptive: Vec<u32>,
}

impl Matched {
    pub(crate) fn bytes(&self) -> usize {
        (self.templates.capacity() + self.descriptive.capacity()) * 4
    }
}

/// Bitsets derived from a previous [`Matched`] set.
#[derive(Debug)]
pub(crate) struct Restriction {
    nodes: Vec<u64>,
    subtree: Vec<u64>,
    descriptive: Vec<u64>,
}

fn set(bits: &mut [u64], index: u32) {
    bits[index as usize / 64] |= 1 << (index % 64);
}

impl Restriction {
    pub(crate) fn new(index: &SignalIndex, matched: &Matched) -> Self {
        let words = index.template_count().div_ceil(64);
        let mut nodes = vec![0; words];
        let mut subtree = vec![0; words];
        for &t in &matched.templates {
            set(&mut nodes, t);
            let mut cursor = t;
            loop {
                if bit(&subtree, cursor) {
                    break;
                }
                set(&mut subtree, cursor);
                let parent = index.parent[cursor as usize];
                if parent == NONE {
                    break;
                }
                cursor = parent;
            }
        }
        let max = matched
            .descriptive
            .iter()
            .max()
            .map_or(0, |&m| m as usize + 1);
        let mut descriptive = vec![0; max.div_ceil(64)];
        for &d in &matched.descriptive {
            set(&mut descriptive, d);
        }
        Self {
            nodes,
            subtree,
            descriptive,
        }
    }
}

pub(crate) struct Outcome {
    pub(crate) keys: Vec<Key>,
    pub(crate) total: u64,
    pub(crate) matched: Option<super::scan::Matched>,
    pub(crate) stats: SearchStats,
}

/// A unit of parallel work; the partition depends only on the index and
/// the worker count and is cached per engine.
#[derive(Debug)]
pub(crate) enum Unit {
    Roots(usize, usize),
    Elements { root: usize, lo: u64, hi: u64 },
    Descriptive,
}

struct TopK {
    cap: usize,
    heap: BinaryHeap<Key>,
}

impl TopK {
    fn offer(
        &mut self,
        rank: u32,
        score: u32,
        depth: u8,
        path: &str,
        unit: Option<&str>,
        ordinal: u64,
    ) {
        if self.cap == 0 {
            return;
        }
        if self.heap.len() == self.cap {
            let worst = self.heap.peek().expect("full heap");
            let better = (rank, score, depth, path, unit, ordinal)
                < (
                    worst.rank,
                    worst.score,
                    worst.depth,
                    worst.path.as_str(),
                    worst.unit.as_deref(),
                    worst.ordinal,
                );
            if !better {
                return;
            }
            self.heap.pop();
        }
        self.heap.push(Key {
            rank,
            score,
            depth,
            path: path.to_owned(),
            unit: unit.map(str::to_owned),
            ordinal,
        });
    }
}

/// Per-node facts passed from the traversal to the evaluation.
#[derive(Clone, Copy)]
pub(crate) struct NodeCtx {
    pub(crate) t: u32,
    pub(crate) ordinal: u64,
    pub(crate) leaf_start: usize,
    pub(crate) delta: u64,
}

pub(crate) struct Worker<'a, 'q> {
    ix: &'a SignalIndex,
    p: &'a Prepared<'q>,
    /// Per-worker clone of the compiled query (thread-local regex caches).
    query: crate::matcher::Query,
    restriction: Option<&'a Restriction>,
    prefilter: bool,
    cancel: Option<&'a crate::CancellationToken>,
    pub(crate) path: String,
    address_text: String,
    tick: u32,
    root_unit: Option<&'a str>,
    topk: TopK,
    total: u64,
    seen: Option<Vec<u64>>,
    matched_descriptive: Vec<u32>,
    pub(crate) stats: SearchStats,
}

impl<'a, 'q> Worker<'a, 'q> {
    pub(crate) fn new(
        ix: &'a SignalIndex,
        p: &'a Prepared<'q>,
        options: &'a SearchOptions,
        restriction: Option<&'a Restriction>,
        cap: usize,
        collect: bool,
    ) -> Self {
        Self {
            ix,
            p,
            query: p.query.clone(),
            restriction,
            prefilter: options.prefilter,
            cancel: options.cancel.as_ref(),
            path: String::with_capacity(256),
            address_text: String::new(),
            tick: 0,
            root_unit: None,
            topk: TopK {
                cap,
                heap: BinaryHeap::with_capacity(cap.min(4096)),
            },
            total: 0,
            seen: collect.then(|| vec![0; ix.template_count().div_ceil(64)]),
            matched_descriptive: Vec::new(),
            stats: SearchStats::default(),
        }
    }

    #[inline]
    pub(crate) fn poll(&mut self) -> Result<()> {
        self.tick += 1;
        if self.tick >= POLL {
            self.tick = 0;
            if self
                .cancel
                .is_some_and(crate::CancellationToken::is_cancelled)
            {
                return Err(EngineError::Cancelled);
            }
        }
        Ok(())
    }

    pub(crate) fn generic_arrays(&self) -> bool {
        self.p.request.generic_arrays
    }

    fn access_subtree(&self, t: u32) -> bool {
        let flags = self.ix.subtree_flags[t as usize];
        if flags & FLAG_LOCAL != 0 && !self.p.request.locals {
            return false;
        }
        match self.p.request.access {
            Access::All => true,
            Access::Static => flags & FLAG_ADDRESS != 0,
            Access::Scalar | Access::Mutable => flags & FLAG_SCALAR != 0,
            Access::Aggregate => flags & FLAG_EXPANDABLE != 0 && flags & FLAG_ADDRESS != 0,
            // The kind of the values below is not summarized.
            Access::Pointer => flags & FLAG_ADDRESS != 0,
        }
    }

    pub(crate) fn access_node(&self, t: u32) -> bool {
        let flags = self.ix.flags[t as usize];
        if flags & FLAG_LOCAL != 0 && !self.p.request.locals {
            return false;
        }
        match self.p.request.access {
            Access::All => true,
            Access::Static => flags & FLAG_ADDRESS != 0,
            Access::Scalar => flags & FLAG_SCALAR != 0,
            Access::Mutable => flags & FLAG_SCALAR != 0 && flags & FLAG_READ_ONLY == 0,
            Access::Aggregate => flags & FLAG_EXPANDABLE != 0 && flags & FLAG_ADDRESS != 0,
            Access::Pointer => flags & FLAG_ADDRESS != 0 && self.ix.is_pointer(t),
        }
    }

    /// True if the subtree of `t` may contain an accepted signal.
    pub(crate) fn subtree(&self, t: u32) -> bool {
        if let Some(r) = self.restriction {
            if !bit(&r.subtree, t) {
                return false;
            }
        }
        if !self.access_subtree(t) {
            return false;
        }
        if !self.prefilter {
            return true;
        }
        let i = t as usize;
        let required = self.p.required;
        let options = self.p.request.options;
        admits(self.ix.subtree_mask[i], required)
            || (options.types && admits(self.ix.subtree_type_mask[i], required))
            || (options.addresses && self.ix.subtree_flags[i] & FLAG_ADDRESS != 0)
            || self.p.context.is_some_and(|c| bit(&c.subtree, t))
    }

    fn annotation(&self, t: u32, ordinal: u64) -> Option<&'a Annotation> {
        let context = self.p.context?;
        if !bit(&context.templates, t) {
            return None;
        }
        let annotations = self.p.request.annotations?;
        let entry = *context.by_ordinal.get(&ordinal)?;
        Some(&annotations.entries[entry as usize].annotation)
    }

    /// Ranks one signal whose path is in `self.path`.
    pub(crate) fn evaluate(&mut self, n: NodeCtx) -> Option<u32> {
        let ix = self.ix;
        let i = n.t as usize;
        if !self.access_node(n.t) {
            return None;
        }
        if let Some(r) = self.restriction {
            if !bit(&r.nodes, n.t) {
                return None;
            }
        }
        if let Some(only) = self.p.request.only {
            if !only.contains(&n.ordinal) {
                return None;
            }
        }
        let options = self.p.request.options;
        let has_address = ix.flags[i] & FLAG_ADDRESS != 0;
        let annotation = self.annotation(n.t, n.ordinal);
        if self.prefilter {
            let required = self.p.required;
            let type_mask = ix.types[ix.ty[i] as usize].mask;
            let admitted = admits(ix.mask[i], required)
                || (options.types && admits(type_mask, required))
                || (options.addresses && has_address && admits(mask::ADDRESS, required))
                || annotation.is_some_and(|_| {
                    self.p.request.annotations.is_some_and(|a| {
                        admits(a.entry_mask(self.p.request.context, n.ordinal), required)
                    })
                });
            if !admitted {
                return None;
            }
        }
        self.stats.evaluated += 1;
        self.address_text.clear();
        if has_address && options.addresses {
            let _ = write!(
                self.address_text,
                "0x{:X}",
                ix.address[i].wrapping_add(n.delta)
            );
        }
        let empty: &[String] = &[];
        let fields = Fields {
            leaf: &self.path[n.leaf_start..],
            path: &self.path,
            ty: ix.type_name(n.t),
            unit: annotation.map_or("", |a| a.unit.as_str()),
            address: &self.address_text,
            description: annotation.map_or("", |a| a.description.as_str()),
            aliases: annotation.map_or(empty, |a| a.aliases.as_slice()),
        };
        self.query.rank(&fields)
    }

    fn offer(&mut self, n: NodeCtx, rank: u32) {
        let ix = self.ix;
        let i = n.t as usize;
        self.total += 1;
        if let Some(seen) = self.seen.as_mut() {
            set(seen, n.t);
        }
        let unit = if ix.flags[i] & FLAG_KEY != 0 {
            self.root_unit
        } else {
            None
        };
        let score = self.p.request.secondary.map_or(0, |score| {
            score(&ScoreInput {
                ordinal: n.ordinal,
                path: &self.path,
                leaf: &self.path[n.leaf_start..],
                type_name: ix.type_name(n.t),
                depth: usize::from(ix.depth[i]),
                unit,
                address: (ix.flags[i] & FLAG_ADDRESS != 0)
                    .then(|| ix.address[i].wrapping_add(n.delta)),
                scalar: ix.flags[i] & FLAG_SCALAR != 0,
                read_only: ix.flags[i] & FLAG_READ_ONLY != 0,
                descriptive: false,
            })
        });
        self.topk
            .offer(rank, score, ix.depth[i], &self.path, unit, n.ordinal);
    }

    fn node(&mut self, n: NodeCtx) -> Result<()> {
        self.poll()?;
        self.stats.visited += 1;
        if let Some(rank) = self.evaluate(n) {
            self.offer(n, rank);
        }
        Ok(())
    }

    /// Visits `t` (already admitted by [`Worker::subtree`]) and descendants.
    fn walk(&mut self, n: NodeCtx) -> Result<()> {
        self.node(n)?;
        let ix = self.ix;
        if let Some(element) = ix.element_child(n.t) {
            let count = ix.shape_of(element).0.count;
            return self.elements(n, element, 0, count);
        }
        for &child in ix.children_of(n.t) {
            if !self.subtree(child) {
                self.stats.pruned += 1;
                continue;
            }
            let len = self.path.len();
            self.path.push('.');
            self.path.push_str(ix.strings.get(ix.name[child as usize]));
            let result = self.walk(NodeCtx {
                t: child,
                ordinal: n.ordinal + ix.rel[child as usize],
                leaf_start: len + 1,
                delta: n.delta,
            });
            self.path.truncate(len);
            result?;
        }
        Ok(())
    }

    fn elements(&mut self, parent: NodeCtx, element: u32, lo: u64, hi: u64) -> Result<()> {
        let ix = self.ix;
        if !self.subtree(element) {
            self.stats.pruned += 1;
            return Ok(());
        }
        let (shape, dims, strides) = ix.shape_of(element);
        let rank = usize::from(shape.rank);
        let mut ords = [0u64; 32];
        ordinals(dims, lo, &mut ords[..rank]);
        let size = ix.size[element as usize];
        let len = self.path.len();
        let hi = if self.p.request.generic_arrays {
            hi.min(lo.saturating_add(1))
        } else {
            hi
        };
        for linear in lo..hi {
            let mut delta = parent.delta;
            for k in 0..rank {
                self.path.push('[');
                if self.p.request.generic_arrays {
                    self.path.push('*');
                } else {
                    push_decimal(&mut self.path, ords[k]);
                }
                self.path.push(']');
                delta = delta.wrapping_add(ords[k].wrapping_mul(strides[k]));
            }
            let result = self.walk(NodeCtx {
                t: element,
                ordinal: parent.ordinal + 1 + linear * size,
                leaf_start: parent.leaf_start,
                delta,
            });
            self.path.truncate(len);
            result?;
            for k in (0..rank).rev() {
                ords[k] += 1;
                if ords[k] < dims[k] {
                    break;
                }
                ords[k] = 0;
            }
        }
        Ok(())
    }

    pub(crate) fn start_root(&mut self, r: usize) -> NodeCtx {
        let ix = self.ix;
        let t = ix.roots[r];
        self.path.clear();
        ix.write_root_path(t, &mut self.path);
        let info = ix.root_info[r];
        self.root_unit = info.unit.is_some().then(|| ix.strings.get(info.unit));
        NodeCtx {
            t,
            ordinal: ix.rel[t as usize],
            leaf_start: self.path.len() - ix.strings.get(ix.name[t as usize]).len(),
            delta: 0,
        }
    }

    fn run(&mut self, unit: &Unit) -> Result<()> {
        match *unit {
            Unit::Roots(start, end) => {
                for r in start..end {
                    let t = self.ix.roots[r];
                    if !self.subtree(t) {
                        self.stats.pruned += 1;
                        self.poll()?;
                        continue;
                    }
                    let n = self.start_root(r);
                    self.walk(n)?;
                }
            }
            Unit::Elements { root, lo, hi } => {
                let t = self.ix.roots[root];
                if self.subtree(t) {
                    let n = self.start_root(root);
                    if lo == 0 {
                        self.node(n)?;
                    }
                    if let Some(element) = self.ix.element_child(t) {
                        self.elements(n, element, lo, hi)?;
                    }
                }
            }
            Unit::Descriptive => self.descriptive()?,
        }
        Ok(())
    }

    fn descriptive(&mut self) -> Result<()> {
        let (Some(annotations), Some(context)) =
            (self.p.request.annotations, self.p.request.context)
        else {
            return Ok(());
        };
        if self.p.request.access != Access::All {
            return Ok(());
        }
        for (k, entry) in annotations.descriptive.iter().enumerate() {
            self.poll()?;
            let k32 = k as u32;
            if entry.context != context {
                continue;
            }
            if let Some(r) = self.restriction {
                if !bit(&r.descriptive, k32) {
                    continue;
                }
            }
            let ordinal = annotations.base + k as u64;
            if self
                .p
                .request
                .only
                .is_some_and(|only| !only.contains(&ordinal))
            {
                continue;
            }
            self.stats.visited += 1;
            if self.prefilter && !admits(entry.mask, self.p.required) {
                continue;
            }
            self.stats.evaluated += 1;
            let rank = rank_descriptive(self.p, annotations, entry, false).map(|h| h.rank);
            if let Some(rank) = rank {
                self.total += 1;
                self.matched_descriptive.push(k32);
                let score = self.p.request.secondary.map_or(0, |score| {
                    score(&ScoreInput {
                        ordinal,
                        path: &entry.name,
                        leaf: &entry.name,
                        type_name: "A2L",
                        depth: 0,
                        unit: None,
                        address: None,
                        scalar: false,
                        read_only: false,
                        descriptive: true,
                    })
                });
                self.topk.offer(rank, score, 0, &entry.name, None, ordinal);
            }
        }
        Ok(())
    }

    /// Evaluates an explicit sorted set of ordinals (favorites).
    fn restricted(&mut self, only: &std::collections::BTreeSet<u64>) -> Result<()> {
        let ix = self.ix;
        let mut chain = Vec::new();
        for &ordinal in only.range(..ix.signal_count()) {
            self.poll()?;
            ix.decode(ordinal, &mut chain)?;
            let leaf_start =
                ix.write_chain_mode(&chain, &mut self.path, self.p.request.generic_arrays);
            let root = chain[0].template;
            let info = ix.root_info[ix.root_index(root)];
            self.root_unit = info.unit.is_some().then(|| ix.strings.get(info.unit));
            let t = chain.last().map_or(root, |s| s.template);
            let delta = ix
                .chain_address(&chain)
                .map_or(0, |a| a.wrapping_sub(ix.address[t as usize]));
            self.node(NodeCtx {
                t,
                ordinal,
                leaf_start,
                delta,
            })?;
        }
        self.descriptive()
    }
}

pub(crate) fn rank_descriptive(
    p: &Prepared<'_>,
    annotations: &crate::Annotations,
    entry: &crate::annotations::Descriptive,
    details: bool,
) -> Option<Hit> {
    let annotation = annotations.descriptive_annotation(entry);
    let empty: &[String] = &[];
    let fields = Fields {
        leaf: &entry.name,
        path: &entry.name,
        ty: "A2L",
        unit: annotation.map_or("", |a| a.unit.as_str()),
        address: "",
        description: annotation.map_or("", |a| a.description.as_str()),
        aliases: annotation.map_or(empty, |a| a.aliases.as_slice()),
    };
    if details {
        p.query.matches(&fields)
    } else {
        p.query.rank(&fields).map(|rank| Hit {
            rank,
            spans: Vec::new(),
            evidence: String::new(),
        })
    }
}

pub(crate) fn units(ix: &SignalIndex, threads: usize) -> Vec<Unit> {
    let mut units = Vec::new();
    let target = (ix.signal_count() / (threads as u64 * 8)).max(4096);
    let mut start = 0;
    let mut cost = 0u64;
    for r in 0..ix.roots.len() {
        let t = ix.roots[r];
        let size = ix.size[t as usize];
        if size > target * 2 {
            if let Some(element) = ix.element_child(t) {
                if start < r {
                    units.push(Unit::Roots(start, r));
                }
                let count = ix.shape_of(element).0.count;
                let per = ix.size[element as usize].max(1);
                let step = (target / per).max(1);
                let mut lo = 0;
                while lo < count {
                    let hi = count.min(lo + step);
                    units.push(Unit::Elements { root: r, lo, hi });
                    lo = hi;
                }
                start = r + 1;
                cost = 0;
                continue;
            }
        }
        cost += size;
        if cost >= target {
            units.push(Unit::Roots(start, r + 1));
            start = r + 1;
            cost = 0;
        }
    }
    if start < ix.roots.len() {
        units.push(Unit::Roots(start, ix.roots.len()));
    }
    units.push(Unit::Descriptive);
    units
}

pub(crate) fn thread_count(options: &SearchOptions, signals: u64) -> usize {
    if signals < options.parallel_threshold {
        return 1;
    }
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let wanted = if options.threads == 0 {
        available
    } else {
        options.threads
    };
    wanted.clamp(1, 64)
}

/// Ranked scan; returns the sorted `window` best keys and the total count.
pub(crate) fn ranked(
    ix: &SignalIndex,
    p: &Prepared<'_>,
    options: &SearchOptions,
    window: usize,
    restriction: Option<&Matched>,
    units: impl FnOnce(usize) -> std::sync::Arc<Vec<Unit>>,
) -> Result<Outcome> {
    let restriction = restriction.map(|m| Restriction::new(ix, m));
    let collect = options.incremental;
    if let Some(only) = p.request.only {
        let mut worker = Worker::new(ix, p, options, restriction.as_ref(), window, collect);
        worker.restricted(only)?;
        return Ok(finish(ix, vec![worker], window));
    }
    // Generic search is bounded by the stored templates, not virtual ordinals.
    // Do not partition an array into billions of concrete work units.
    if p.request.generic_arrays {
        let mut worker = Worker::new(ix, p, options, restriction.as_ref(), window, collect);
        worker.run(&Unit::Roots(0, ix.roots.len()))?;
        worker.run(&Unit::Descriptive)?;
        return Ok(finish(ix, vec![worker], window));
    }
    let threads = thread_count(options, ix.signal_count());
    let units = units(threads);
    if threads <= 1 {
        let mut worker = Worker::new(ix, p, options, restriction.as_ref(), window, collect);
        for unit in units.iter() {
            worker.run(unit)?;
        }
        return Ok(finish(ix, vec![worker], window));
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed = std::sync::atomic::AtomicBool::new(false);
    let restriction = restriction.as_ref();
    let workers = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<Worker<'_, '_>> {
                    let mut worker = Worker::new(ix, p, options, restriction, window, collect);
                    loop {
                        if failed.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(EngineError::Cancelled);
                        }
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(unit) = units.get(i) else {
                            return Ok(worker);
                        };
                        if let Err(error) = worker.run(unit) {
                            failed.store(true, std::sync::atomic::Ordering::Relaxed);
                            return Err(error);
                        }
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(Err(EngineError::Cancelled)))
            .collect::<Vec<_>>()
    });
    let mut done = Vec::with_capacity(threads);
    let mut first_error = None;
    for worker in workers {
        match worker {
            Ok(worker) => done.push(worker),
            Err(error) => {
                if first_error.is_none() || error != EngineError::Cancelled {
                    first_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    let mut outcome = finish(ix, done, window);
    outcome.stats.threads = threads;
    Ok(outcome)
}

fn finish(ix: &SignalIndex, workers: Vec<Worker<'_, '_>>, window: usize) -> Outcome {
    let mut keys = Vec::new();
    let mut total = 0;
    let mut stats = SearchStats {
        threads: 1,
        ..SearchStats::default()
    };
    let mut seen: Option<Vec<u64>> = None;
    let mut descriptive = Vec::new();
    for worker in workers {
        total += worker.total;
        stats.visited += worker.stats.visited;
        stats.evaluated += worker.stats.evaluated;
        stats.pruned += worker.stats.pruned;
        keys.extend(worker.topk.heap.into_vec());
        descriptive.extend(worker.matched_descriptive);
        if let Some(local) = worker.seen {
            match seen.as_mut() {
                Some(all) => all.iter_mut().zip(local).for_each(|(a, b)| *a |= b),
                None => seen = Some(local),
            }
        }
    }
    keys.sort_unstable();
    keys.truncate(window);
    let matched = seen.map(|bits| {
        let mut templates = Vec::new();
        for (w, &word) in bits.iter().enumerate() {
            let mut word = word;
            while word != 0 {
                templates.push((w * 64) as u32 + word.trailing_zeros());
                word &= word - 1;
            }
        }
        templates.retain(|&t| (t as usize) < ix.template_count());
        descriptive.sort_unstable();
        Matched {
            templates,
            descriptive,
        }
    });
    Outcome {
        keys,
        total,
        matched,
        stats,
    }
}

/// Leaf start and full hit of one ordinal under the request filters.
pub(crate) fn describe(
    ix: &SignalIndex,
    p: &Prepared<'_>,
    ordinal: u64,
) -> Result<(usize, Option<Hit>)> {
    if ordinal >= ix.signal_count() {
        let annotations = p.request.annotations.ok_or(EngineError::UnknownSignal)?;
        let entry = annotations
            .descriptive(ordinal)
            .ok_or(EngineError::UnknownSignal)?;
        let visible = Some(entry.context) == p.request.context
            && p.request.access == Access::All
            && p.request.only.is_none_or(|only| only.contains(&ordinal));
        return Ok((
            0,
            visible
                .then(|| rank_descriptive(p, annotations, entry, true))
                .flatten(),
        ));
    }
    let mut chain = Vec::new();
    ix.decode(ordinal, &mut chain)?;
    let mut path = String::new();
    let leaf_start = ix.write_chain_mode(&chain, &mut path, p.request.generic_arrays);
    let t = chain.last().ok_or(EngineError::UnknownSignal)?.template;
    let options = SearchOptions {
        prefilter: false,
        cancel: None,
        ..SearchOptions::default()
    };
    let mut worker = Worker::new(ix, p, &options, None, 0, false);
    worker.path = path;
    let delta = ix
        .chain_address(&chain)
        .map_or(0, |a| a.wrapping_sub(ix.address[t as usize]));
    if !worker.access_node(t) || p.request.only.is_some_and(|only| !only.contains(&ordinal)) {
        return Ok((leaf_start, None));
    }
    let i = t as usize;
    let mut address = String::new();
    if ix.flags[i] & FLAG_ADDRESS != 0 && p.request.options.addresses {
        let _ = write!(address, "0x{:X}", ix.address[i].wrapping_add(delta));
    }
    let annotation = worker.annotation(t, ordinal);
    let empty: &[String] = &[];
    let fields = Fields {
        leaf: &worker.path[leaf_start..],
        path: &worker.path,
        ty: ix.type_name(t),
        unit: annotation.map_or("", |a| a.unit.as_str()),
        address: &address,
        description: annotation.map_or("", |a| a.description.as_str()),
        aliases: annotation.map_or(empty, |a| a.aliases.as_slice()),
    };
    Ok((leaf_start, p.query.matches(&fields)))
}
