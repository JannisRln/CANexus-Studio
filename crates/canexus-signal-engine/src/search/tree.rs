//! Hierarchical result pages in preorder.
//!
//! Unfiltered (empty query, no restriction): a signal is visible when all of
//! its ancestors are expanded; only expanded subtrees are traversed.
//! Filtered: each match is shown with all its ancestors; a collapsed
//! ancestor is shown but hides its descendants. Once a collapsed ancestor
//! is shown, the rest of its subtree cannot change the page and is skipped.

use super::scan::{rank_descriptive, NodeCtx, Worker};
use super::{Access, Prepared, SearchOptions};
use crate::index::{nav::ordinals, nav::push_decimal, SignalIndex, FLAG_EXPANDABLE};
use crate::sync::SignalId;
use crate::Result;
use std::collections::{BTreeSet, VecDeque};

/// Tree view state. Ordinals belong to the searched generation.
#[derive(Clone, Copy, Debug)]
pub struct TreeRequest<'a> {
    pub expanded: &'a BTreeSet<u64>,
    pub collapsed: &'a BTreeSet<u64>,
    pub offset: usize,
    pub page_size: usize,
    /// Move the page so that this ordinal is in its middle. `offset` applies
    /// if the ordinal is not shown.
    pub reveal: Option<u64>,
}

/// One visible tree row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeRow {
    pub id: SignalId,
    pub depth: usize,
    /// Match rank, or `None` for an ancestor shown only for context.
    pub rank: Option<u32>,
    pub expandable: bool,
    pub descriptive: bool,
}

/// A page of visible tree rows with the total visible row count.
#[derive(Clone, Debug)]
pub struct TreePage {
    pub rows: Vec<TreeRow>,
    pub total: u64,
    /// Effective offset (moved when revealing a row).
    pub offset: usize,
}

struct Tree<'a, 'w, 'q> {
    worker: Worker<'w, 'q>,
    ix: &'a SignalIndex,
    request: &'a TreeRequest<'a>,
    filtered: bool,
    rows: Vec<TreeRow>,
    total: u64,
    offset: usize,
    /// Rows before the one to reveal; `None` once it is found or if there is
    /// none to reveal.
    before: Option<VecDeque<TreeRow>>,
    last: Option<u64>,
    stack: Vec<(u64, u8, bool)>,
    cut: Option<usize>,
}

impl Tree<'_, '_, '_> {
    fn emit(
        &mut self,
        ordinal: u64,
        depth: usize,
        rank: Option<u32>,
        expandable: bool,
        descriptive: bool,
    ) {
        let row = TreeRow {
            id: SignalId {
                generation: self.ix.generation(),
                ordinal,
            },
            depth,
            rank,
            expandable,
            descriptive,
        };
        if let Some(mut before) = self.before.take() {
            if self.request.reveal == Some(ordinal) {
                self.offset = usize::try_from(self.total)
                    .unwrap_or(usize::MAX)
                    .saturating_sub(before.len());
                self.rows = before.into();
            } else {
                before.push_back(row);
                if before.len() > self.request.page_size / 2 {
                    before.pop_front();
                }
                self.before = Some(before);
            }
        }
        if self.total >= self.offset as u64 && self.rows.len() < self.request.page_size {
            self.rows.push(row);
        }
        self.total += 1;
    }

    /// Applies one matching row; returns the depth of a shown collapsed
    /// ancestor whose remaining subtree can be skipped.
    fn matched(
        &mut self,
        ordinal: u64,
        depth: usize,
        rank: u32,
        expandable: bool,
        descriptive: bool,
    ) -> Option<usize> {
        for i in 0..self.stack.len() {
            let (parent, parent_depth, parent_expandable) = self.stack[i];
            if self.filtered && self.last.is_none_or(|last| last < parent) {
                self.emit(
                    parent,
                    usize::from(parent_depth),
                    None,
                    parent_expandable,
                    false,
                );
                self.last = Some(parent);
            }
            let collapsed = if self.filtered {
                self.request.collapsed.contains(&parent)
            } else {
                !self.request.expanded.contains(&parent)
            };
            if collapsed {
                return Some(i);
            }
        }
        self.emit(ordinal, depth, Some(rank), expandable, descriptive);
        self.last = Some(ordinal);
        None
    }

    fn node(&mut self, n: NodeCtx) -> Result<()> {
        self.worker.poll()?;
        self.worker.stats.visited += 1;
        let i = n.t as usize;
        let depth = usize::from(self.ix.depth[i]);
        let expandable = self.ix.flags[i] & FLAG_EXPANDABLE != 0;
        if let Some(rank) = self.worker.evaluate(n) {
            if let Some(level) = self.matched(n.ordinal, depth, rank, expandable, false) {
                self.cut = Some(level);
                return Ok(());
            }
        }
        // Children of a shown, collapsed (or unexpanded) row stay hidden.
        let open = if self.filtered {
            !(self.request.collapsed.contains(&n.ordinal)
                && self.last.is_some_and(|l| l >= n.ordinal))
        } else {
            self.request.expanded.contains(&n.ordinal)
        };
        if !open {
            return Ok(());
        }
        self.stack.push((n.ordinal, self.ix.depth[i], expandable));
        let result = self.children(n);
        self.stack.pop();
        if self.cut == Some(self.stack.len()) {
            self.cut = None;
        }
        result
    }

    fn children(&mut self, n: NodeCtx) -> Result<()> {
        let ix = self.ix;
        if let Some(element) = ix.element_child(n.t) {
            if !self.worker.subtree(element) {
                return Ok(());
            }
            let (shape, dims, strides) = ix.shape_of(element);
            let rank = usize::from(shape.rank);
            let size = ix.size[element as usize];
            let len = self.worker.path.len();
            let mut ords = [0u64; 32];
            let count = if self.worker.generic_arrays() {
                shape.count.min(1)
            } else {
                shape.count
            };
            for linear in 0..count {
                if self.cut.is_some() {
                    break;
                }
                ordinals(dims, linear, &mut ords[..rank]);
                let mut delta = n.delta;
                for k in 0..rank {
                    self.worker.path.push('[');
                    if self.worker.generic_arrays() {
                        self.worker.path.push('*');
                    } else {
                        push_decimal(&mut self.worker.path, ords[k]);
                    }
                    self.worker.path.push(']');
                    delta = delta.wrapping_add(ords[k].wrapping_mul(strides[k]));
                }
                let result = self.node(NodeCtx {
                    t: element,
                    ordinal: n.ordinal + 1 + linear * size,
                    leaf_start: n.leaf_start,
                    delta,
                });
                self.worker.path.truncate(len);
                result?;
            }
            return Ok(());
        }
        for &child in ix.children_of(n.t) {
            if self.cut.is_some() {
                break;
            }
            if !self.worker.subtree(child) {
                continue;
            }
            let len = self.worker.path.len();
            self.worker.path.push('.');
            self.worker
                .path
                .push_str(ix.strings.get(ix.name[child as usize]));
            let result = self.node(NodeCtx {
                t: child,
                ordinal: n.ordinal + ix.rel[child as usize],
                leaf_start: len + 1,
                delta: n.delta,
            });
            self.worker.path.truncate(len);
            result?;
        }
        Ok(())
    }
}

pub(crate) fn page(
    ix: &SignalIndex,
    p: &Prepared<'_>,
    request: &TreeRequest<'_>,
    options: &SearchOptions,
) -> Result<TreePage> {
    let filtered = p.request.filtered();
    let mut tree = Tree {
        worker: Worker::new(ix, p, options, None, 0, false),
        ix,
        request,
        filtered,
        rows: Vec::new(),
        total: 0,
        offset: request.offset,
        before: request.reveal.map(|_| VecDeque::new()),
        last: None,
        stack: Vec::new(),
        cut: None,
    };
    for (r, &t) in ix.roots.iter().enumerate() {
        if !tree.worker.subtree(t) {
            continue;
        }
        let n = tree.worker.start_root(r);
        tree.node(n)?;
        tree.cut = None;
    }
    if let (Some(annotations), Some(context)) = (p.request.annotations, p.request.context) {
        if p.request.access == Access::All {
            for (k, entry) in annotations.descriptive.iter().enumerate() {
                let ordinal = annotations.base + k as u64;
                if entry.context != context
                    || p.request.only.is_some_and(|only| !only.contains(&ordinal))
                {
                    continue;
                }
                if let Some(hit) = rank_descriptive(p, annotations, entry, false) {
                    tree.stack.clear();
                    tree.matched(ordinal, 0, hit.rank, false, true);
                }
            }
        }
    }
    Ok(TreePage {
        rows: tree.rows,
        total: tree.total,
        offset: tree.offset,
    })
}
