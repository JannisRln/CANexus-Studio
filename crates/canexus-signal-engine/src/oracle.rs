//! Exhaustive reference search and the materialized legacy baseline.
//!
//! [`exhaustive`] evaluates every signal through ordinal decoding (a code
//! path independent of the traversal kernel) and sorts all matches by the
//! engine's ranking key. Differential tests compare engine pages against it.
//!
//! [`Materialized`] reproduces the former Signal Explorer strategy: one
//! owned row per concrete signal and a linear scan with a bounded heap. It
//! is the "existing implementation" baseline of the benchmarks.

use crate::index::{SignalIndex, FLAG_KEY};
use crate::matcher::{Fields, Query};
use crate::search::{Access, ScoreInput, SearchQuery};
use crate::{mask, EngineError, Result};
use std::collections::BinaryHeap;

/// One reference match.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct OracleHit {
    pub rank: u32,
    pub score: u32,
    pub depth: u8,
    pub path: String,
    pub unit: Option<String>,
    pub ordinal: u64,
}

/// All matches of `request`, sorted by the engine ranking key.
pub fn exhaustive(index: &SignalIndex, request: &SearchQuery<'_>) -> Result<Vec<OracleHit>> {
    Reference::new(index)?.search(index, request)
}

/// Metadata of every signal, decoded once for repeated reference searches.
#[derive(Debug)]
pub struct Reference {
    rows: Vec<crate::index::SignalMetadata>,
}

impl Reference {
    /// Decodes all signals of `index` (memory grows with the count).
    pub fn new(index: &SignalIndex) -> Result<Self> {
        let rows = (0..index.signal_count())
            .map(|ordinal| index.metadata(index.signal(ordinal)?))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { rows })
    }

    /// All matches of `request`, sorted by the engine ranking key.
    pub fn search(&self, index: &SignalIndex, request: &SearchQuery<'_>) -> Result<Vec<OracleHit>> {
        let query = Query::new(request.text, request.options).map_err(EngineError::InvalidQuery)?;
        let mut hits = Vec::new();
        for meta in &self.rows {
            let ordinal = meta.id.ordinal;
            let meta = meta.clone();
            let allowed = match request.access {
                Access::All => true,
                Access::Static => meta.address.is_some(),
                Access::Scalar => meta.scalar,
                Access::Mutable => meta.scalar && !meta.read_only,
                Access::Aggregate => meta.expandable && meta.address.is_some(),
                Access::Pointer => meta.pointer && meta.address.is_some(),
            };
            let allowed = allowed && (request.locals || !meta.local);
            if !allowed || request.only.is_some_and(|only| !only.contains(&ordinal)) {
                continue;
            }
            let annotation = request
                .annotations
                .zip(request.context)
                .and_then(|(a, c)| a.get(c, ordinal));
            let address = meta
                .address
                .map_or_else(String::new, |a| format!("0x{a:X}"));
            let empty: &[String] = &[];
            let fields = Fields {
                leaf: meta.leaf(),
                path: &meta.path,
                ty: &meta.type_name,
                unit: annotation.map_or("", |a| a.unit.as_str()),
                address: &address,
                description: annotation.map_or("", |a| a.description.as_str()),
                aliases: annotation.map_or(empty, |a| a.aliases.as_slice()),
            };
            let Some(rank) = query.rank(&fields) else {
                continue;
            };
            let unit = meta.selector.as_ref().and(meta.unit.clone());
            let score = request.secondary.map_or(0, |score| {
                score(&ScoreInput {
                    ordinal,
                    path: &meta.path,
                    leaf: meta.leaf(),
                    type_name: &meta.type_name,
                    depth: meta.depth,
                    unit: unit.as_deref(),
                    address: meta.address,
                    scalar: meta.scalar,
                    read_only: meta.read_only,
                    descriptive: false,
                })
            });
            hits.push(OracleHit {
                rank,
                score,
                depth: meta.depth as u8,
                path: meta.path,
                unit,
                ordinal,
            });
        }
        if let (Some(annotations), Some(context)) = (request.annotations, request.context) {
            for (k, entry) in annotations.descriptive_entries().iter().enumerate() {
                let ordinal = index.signal_count() + k as u64;
                if entry.context != context
                    || request.access != Access::All
                    || request.only.is_some_and(|only| !only.contains(&ordinal))
                {
                    continue;
                }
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
                if let Some(rank) = query.rank(&fields) {
                    let score = request.secondary.map_or(0, |score| {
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
                    hits.push(OracleHit {
                        rank,
                        score,
                        depth: 0,
                        path: entry.name.clone(),
                        unit: None,
                        ordinal,
                    });
                }
            }
        }
        hits.sort_unstable();
        Ok(hits)
    }
}

/// One owned row of the materialized baseline.
#[derive(Clone, Debug)]
pub struct Row {
    pub path: String,
    pub leaf: String,
    pub ty: String,
    pub address: String,
    pub depth: usize,
    pub unit: Option<String>,
    pub mask: u64,
}

/// Fully materialized rows, as retained by the former presentation cache.
#[derive(Debug, Default)]
pub struct Materialized {
    pub rows: Vec<Row>,
}

impl Materialized {
    /// Materializes every concrete signal (memory grows with the count).
    pub fn from_index(index: &SignalIndex) -> Result<Self> {
        let mut rows = Vec::with_capacity(usize::try_from(index.signal_count()).unwrap_or(0));
        let mut chain = Vec::new();
        let mut path = String::new();
        for ordinal in 0..index.signal_count() {
            index.decode(ordinal, &mut chain)?;
            let leaf_start = index.write_chain(&chain, &mut path);
            let t = chain.last().map_or(0, |s| s.template);
            let root = chain[0].template;
            let info = index.root_info[index.root_index(root)];
            rows.push(Row {
                leaf: path[leaf_start..].to_owned(),
                ty: index.type_name(t).to_owned(),
                address: index
                    .chain_address(&chain)
                    .map_or_else(String::new, |a| format!("0x{a:X}")),
                depth: usize::from(index.depth[t as usize]),
                unit: (index.flags[t as usize] & FLAG_KEY != 0 && info.unit.is_some())
                    .then(|| index.strings.get(info.unit).to_owned()),
                mask: mask::text_mask(&path),
                path: path.clone(),
            });
        }
        Ok(Self { rows })
    }

    /// Approximate heap bytes of all rows.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        self.rows.capacity() * std::mem::size_of::<Row>()
            + self
                .rows
                .iter()
                .map(|r| {
                    r.path.capacity()
                        + r.leaf.capacity()
                        + r.ty.capacity()
                        + r.address.capacity()
                        + r.unit.as_ref().map_or(0, String::capacity)
                })
                .sum::<usize>()
    }

    /// Legacy linear scan: rank every row, keep the best `window` in a
    /// heap. Returns `(total, sorted ordinals)`.
    pub fn search(&self, query: &Query, window: usize) -> (u64, Vec<u64>) {
        let mut heap: BinaryHeap<(u32, usize, &str, Option<&str>, usize)> = BinaryHeap::new();
        let mut total = 0;
        for (id, row) in self.rows.iter().enumerate() {
            let fields = Fields {
                leaf: &row.leaf,
                path: &row.path,
                ty: &row.ty,
                address: &row.address,
                ..Fields::default()
            };
            if let Some(rank) = query.rank(&fields) {
                total += 1;
                let key = (rank, row.depth, row.path.as_str(), row.unit.as_deref(), id);
                if heap.len() < window {
                    heap.push(key);
                } else if heap.peek().is_some_and(|worst| key < *worst) {
                    heap.pop();
                    heap.push(key);
                }
            }
        }
        let ordinals = heap
            .into_sorted_vec()
            .into_iter()
            .map(|k| k.4 as u64)
            .collect();
        (total, ordinals)
    }
}
