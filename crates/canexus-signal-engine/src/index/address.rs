//! From an address to the variable that lies there.

use std::sync::Arc;

use super::{nav::Step0, SignalIndex};
use crate::sync::SignalId;

/// The most exact signal that holds a range of addresses.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Located {
    pub id: SignalId,
    /// Bytes from the start of the signal to the address.
    pub offset: u64,
    /// The range goes on behind the root variable of the signal.
    pub beyond: bool,
}

/// A root variable from `start` up to but not including `end`.
#[derive(Clone, Copy, Debug)]
struct Span {
    start: u64,
    end: u64,
    /// Highest `end` up to here in ascending order of `start`.
    reach: u64,
    root: u32,
}

/// Root variables of an index in order of their address.
#[derive(Debug)]
pub struct AddressMap {
    index: Arc<SignalIndex>,
    spans: Vec<Span>,
}

impl AddressMap {
    /// Orders the variables of `index` that have a fixed address and a size.
    /// Linkers leave variables they removed at address 0; those are left out.
    #[must_use]
    pub fn new(index: Arc<SignalIndex>) -> Self {
        let mut spans: Vec<Span> = index
            .roots
            .iter()
            .filter_map(|&root| {
                let start = index.chain_address(&[Step0 {
                    template: root,
                    linear: 0,
                }])?;
                let end = start.checked_add(index.byte_size(root)?)?;
                (start > 0).then_some(Span {
                    start,
                    end,
                    reach: end,
                    root,
                })
            })
            .collect();
        spans.sort_unstable_by_key(|span| (span.start, span.end, span.root));
        let mut reach = 0;
        for span in &mut spans {
            reach = reach.max(span.end);
            span.reach = reach;
        }
        Self { index, spans }
    }

    /// The index whose signals are found.
    #[must_use]
    pub fn index(&self) -> &Arc<SignalIndex> {
        &self.index
    }

    /// The signal at `length` bytes from `address`: the innermost one that
    /// holds all of them, or the one at `address` if no variable does. `None`
    /// if nothing is known there, or if variables with different names are.
    #[must_use]
    pub fn find(&self, address: u64, length: u64) -> Option<Located> {
        let length = length.max(1);
        let after = self.spans.partition_point(|span| span.start <= address);
        let mut found: Option<Span> = None;
        for span in self.spans[..after].iter().rev() {
            if span.reach <= address {
                break;
            }
            if span.end <= address {
                continue;
            }
            // One variable can be described in several units.
            match found {
                Some(other) if !self.same(other, *span) => return None,
                _ => found = Some(*span),
            }
        }
        let span = found?;
        let offset = address - span.start;
        let beyond = span.end - address < length;
        let mut chain = vec![Step0 {
            template: span.root,
            linear: 0,
        }];
        let offset = self.descend(&mut chain, offset, if beyond { 1 } else { length });
        Some(Located {
            id: SignalId {
                generation: self.index.generation(),
                ordinal: self.index.encode(&chain),
            },
            offset,
            beyond,
        })
    }

    fn same(&self, a: Span, b: Span) -> bool {
        let path = |root| {
            let mut path = String::new();
            self.index.write_root_path(root, &mut path);
            path
        };
        (a.start, a.end) == (b.start, b.end) && path(a.root) == path(b.root)
    }

    /// Goes down to the innermost part that alone holds `length` bytes from
    /// `offset`, and returns the offset in it.
    fn descend(&self, chain: &mut Vec<Step0>, mut offset: u64, length: u64) -> u64 {
        while let Some(&Step0 { template, .. }) = chain.last() {
            let next = match self.index.element_child(template) {
                Some(element) => self.element(element, offset, length),
                None => self.member(chain, template, offset, length),
            };
            let Some((step, rest)) = next else {
                break;
            };
            chain.push(step);
            offset = rest;
        }
        offset
    }

    fn element(&self, element: u32, offset: u64, length: u64) -> Option<(Step0, u64)> {
        let (_, dims, strides) = self.index.shape_of(element);
        let (mut rest, mut linear) = (offset, 0u64);
        for (&dim, &stride) in dims.iter().zip(strides) {
            let ordinal = rest.checked_div(stride).filter(|ordinal| *ordinal < dim)?;
            rest -= ordinal * stride;
            linear = linear * dim + ordinal;
        }
        let inside = rest.checked_add(length)? <= self.index.byte_size(element)?;
        let step = Step0 {
            template: element,
            linear,
        };
        inside.then_some((step, rest))
    }

    /// The only member that holds the bytes. Members of a union and bit fields
    /// share bytes, so the structure itself is the answer there.
    fn member(
        &self,
        chain: &[Step0],
        template: u32,
        offset: u64,
        length: u64,
    ) -> Option<(Step0, u64)> {
        let start = self.index.chain_address(chain)?;
        let mut found = None;
        for &child in self.index.children_of(template) {
            let step = Step0 {
                template: child,
                linear: 0,
            };
            let mut inner = chain.to_vec();
            inner.push(step);
            let Some(at) = self
                .index
                .chain_address(&inner)
                .and_then(|address| address.checked_sub(start))
            else {
                continue;
            };
            let Some(size) = self.index.byte_size(child) else {
                continue;
            };
            let Some(rest) = offset.checked_sub(at) else {
                continue;
            };
            if rest >= size {
                continue;
            }
            // Another member at the first byte: which one is meant is open.
            if found.replace((step, rest, size)).is_some() {
                return None;
            }
        }
        found
            .filter(|(_, rest, size)| size - rest >= length)
            .map(|(step, rest, _)| (step, rest))
    }
}
