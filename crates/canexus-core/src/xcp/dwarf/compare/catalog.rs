//! Deterministic comparison of discovered DWARF variable identities.
//!
//! Keys are raw names, not addresses or DIE offsets. A named key absent from
//! one catalog is not proof that the underlying firmware object was removed:
//! optimization/debug settings may change which variables are discoverable.

use super::{compare_results, Comparison, LayoutError, Limits, Outcome, WalkBudget};
use crate::xcp::{
    dwarf::{Catalog, Kind, Node},
    metadata,
};

pub const MAX_VARIABLES: usize = 500_000;
pub const MAX_SCOPE_PARTS: usize = 2_000_000;
pub const MAX_LAYOUT_WORK: usize = 64_000_000;

/// Bounds the index and aggregate signature walk. Parser limits remain separate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiffLimits {
    /// Maximum total variables across the two input catalogs.
    pub max_variables: usize,
    /// Maximum total stored ancestor name references across both indices.
    pub max_scope_parts: usize,
    /// Aggregate type-signature node visits across both inputs.
    pub max_layout_work: usize,
    /// Per-side, per-symbol signature limits.
    pub layout: Limits,
}

impl Default for DiffLimits {
    fn default() -> Self {
        Self {
            max_variables: MAX_VARIABLES,
            max_scope_parts: MAX_SCOPE_PARTS,
            max_layout_work: 8_000_000,
            layout: Limits::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiffError {
    InvalidBudget,
    LimitExceeded,
    AllocationFailed,
    /// An empty DWARF catalog cannot establish absence of symbols.
    MissingDwarf { before: bool, after: bool },
}

/// Exact logical key in deterministic raw-byte order. Scope runs from outer
/// to inner, excluding the compilation unit. Names need not be UTF-8.
#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Key<'elf> {
    pub root: &'elf [u8],
    pub unit: &'elf [u8],
    pub scope: Vec<&'elf [u8]>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Unkeyed {
    /// Variables without a nonempty name or fully named CU/scope.
    pub before: usize,
    pub after: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    /// Discovered only in the after catalog, not proof of firmware addition.
    Added,
    /// Discovered only in the before catalog, not proof of firmware removal.
    Removed,
    /// Multiple variables share this exact name/unit/scope on either side.
    Ambiguous,
    Compared(Outcome),
}

/// A single logical key; duplicate occurrences are never arbitrarily paired.
#[derive(Debug)]
pub struct Row<'elf> {
    pub key: Key<'elf>,
    pub before_count: usize,
    pub after_count: usize,
    pub change: Change,
    /// Present when both sides have one matching variable and resolution ran.
    pub comparison: Option<Comparison>,
}

struct Entry<'catalog, 'elf> {
    key: Key<'elf>,
    node: &'catalog Node<'elf>,
}

fn index<'catalog, 'elf>(
    catalog: &'catalog Catalog<'elf>,
    variables: &mut usize,
    scope_parts: &mut usize,
) -> Result<(Vec<Entry<'catalog, 'elf>>, usize), DiffError> {
    let mut entries = Vec::new();
    let mut unkeyed = 0;
    for node in catalog.nodes().iter().filter(|n| n.kind == Kind::Variable) {
        *variables = variables.checked_sub(1).ok_or(DiffError::LimitExceeded)?;
        let Some(key) = key(catalog, node, scope_parts)? else {
            unkeyed += 1;
            continue;
        };
        entries
            .try_reserve(1)
            .map_err(|_| DiffError::AllocationFailed)?;
        entries.push(Entry { key, node });
    }
    entries.sort_unstable_by(|a, b| a.key.cmp(&b.key).then(a.node.id.cmp(&b.node.id)));
    Ok((entries, unkeyed))
}

fn key<'elf>(
    catalog: &Catalog<'elf>,
    node: &Node<'elf>,
    scope_parts: &mut usize,
) -> Result<Option<Key<'elf>>, DiffError> {
    let Some(root) = node.name.filter(|n| !n.is_empty()) else {
        return Ok(None);
    };
    let mut scope = Vec::new();
    let mut parent = node.parent;
    for _ in 0..=128 {
        let Some(ancestor) = parent.and_then(|id| catalog.get(id)) else {
            return Ok(None);
        };
        let Some(name) = ancestor.name.filter(|n| !n.is_empty()) else {
            return Ok(None);
        };
        if ancestor.kind == Kind::CompilationUnit {
            if ancestor.parent.is_some() {
                return Ok(None);
            }
            scope.reverse();
            return Ok(Some(Key {
                root,
                unit: name,
                scope,
            }));
        }
        // Charge even discarded paths; never repeatedly allocate beyond the
        // caller's total scope budget on malformed or unnamed ancestors.
        *scope_parts = scope_parts.checked_sub(1).ok_or(DiffError::LimitExceeded)?;
        scope
            .try_reserve(1)
            .map_err(|_| DiffError::AllocationFailed)?;
        scope.push(name);
        parent = ancestor.parent;
    }
    Ok(None)
}

/// Streaming merge of two sorted identity indices. Does not allocate a row
/// for every symbol or expand array elements. Build and consume off the
/// capture/UI thread. The two immutable catalogs remain borrowed.
pub struct Diff<'catalog, 'elf> {
    before: &'catalog Catalog<'elf>,
    after: &'catalog Catalog<'elf>,
    left: std::iter::Peekable<std::vec::IntoIter<Entry<'catalog, 'elf>>>,
    right: std::iter::Peekable<std::vec::IntoIter<Entry<'catalog, 'elf>>>,
    unkeyed: Unkeyed,
    budget: WalkBudget,
}

impl<'catalog, 'elf> Diff<'catalog, 'elf> {
    /// Index both catalogs before emitting any result. Index limits fail the
    /// entire comparison rather than silently truncating discovery.
    pub fn new(
        before: &'catalog Catalog<'elf>,
        after: &'catalog Catalog<'elf>,
        limits: DiffLimits,
    ) -> Result<Self, DiffError> {
        if limits.max_variables == 0
            || limits.max_variables > MAX_VARIABLES
            || limits.max_scope_parts > MAX_SCOPE_PARTS
            || limits.max_layout_work == 0
            || limits.max_layout_work > MAX_LAYOUT_WORK
            || limits.layout.max_nodes == 0
            || limits.layout.max_nodes > super::MAX_NODES
            || limits.layout.max_depth > super::MAX_DEPTH
        {
            return Err(DiffError::InvalidBudget);
        }
        let missing_before = before.nodes().is_empty();
        let missing_after = after.nodes().is_empty();
        if missing_before || missing_after {
            return Err(DiffError::MissingDwarf {
                before: missing_before,
                after: missing_after,
            });
        }
        let mut variables = limits.max_variables;
        let mut scope_parts = limits.max_scope_parts;
        let (left, before_unkeyed) = index(before, &mut variables, &mut scope_parts)?;
        let (right, after_unkeyed) = index(after, &mut variables, &mut scope_parts)?;
        Ok(Self {
            before,
            after,
            left: left.into_iter().peekable(),
            right: right.into_iter().peekable(),
            unkeyed: Unkeyed {
                before: before_unkeyed,
                after: after_unkeyed,
            },
            budget: WalkBudget {
                limits: limits.layout,
                remaining: limits.max_layout_work,
            },
        })
    }

    /// Counts excluded identities. Nonzero counts prevent claiming complete
    /// catalog equality even if all returned keys match.
    #[must_use]
    pub const fn unkeyed(&self) -> Unkeyed {
        self.unkeyed
    }

    /// Remaining aggregate type-signature budget.
    #[must_use]
    pub const fn remaining_layout_work(&self) -> usize {
        self.budget.remaining
    }
}

type Entries<'catalog, 'elf> = std::iter::Peekable<std::vec::IntoIter<Entry<'catalog, 'elf>>>;

fn group<'catalog, 'elf>(
    entries: &mut Entries<'catalog, 'elf>,
    key: &Key<'elf>,
) -> (usize, Option<&'catalog Node<'elf>>) {
    let mut count = 0;
    let mut node = None;
    while entries.peek().is_some_and(|entry| &entry.key == key) {
        let entry = entries.next().expect("peeked entry");
        count += 1;
        node = Some(entry.node);
    }
    (count, if count == 1 { node } else { None })
}

impl<'elf> Iterator for Diff<'_, 'elf> {
    type Item = Row<'elf>;

    fn next(&mut self) -> Option<Self::Item> {
        let from_left = match (self.left.peek(), self.right.peek()) {
            (Some(a), Some(b)) => a.key <= b.key,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => return None,
        };
        let entry = if from_left {
            self.left.next()?
        } else {
            self.right.next()?
        };
        let key = entry.key;
        let (mut before_count, mut before_node) = group(&mut self.left, &key);
        let (mut after_count, mut after_node) = group(&mut self.right, &key);
        if from_left {
            before_count += 1;
            before_node = (before_count == 1).then_some(entry.node);
        } else {
            after_count += 1;
            after_node = (after_count == 1).then_some(entry.node);
        }
        let mut comparison = None;
        let change = if before_count > 1 || after_count > 1 {
            Change::Ambiguous
        } else if before_count == 0 {
            Change::Added
        } else if after_count == 0 {
            Change::Removed
        } else {
            if self.budget.remaining == 0 {
                Change::Compared(Outcome::Indeterminate {
                    before: Some(LayoutError::LimitExceeded),
                    after: Some(LayoutError::LimitExceeded),
                })
            } else {
                let a = metadata::resolve_root(self.before, before_node.expect("unique before"), &[]);
                let b = metadata::resolve_root(self.after, after_node.expect("unique after"), &[]);
                let result = compare_results(self.before, self.after, a, b, &mut self.budget);
                comparison = Some(result);
                Change::Compared(result.outcome)
            }
        };
        Some(Row {
            key,
            before_count,
            after_count,
            change,
            comparison,
        })
    }
}
