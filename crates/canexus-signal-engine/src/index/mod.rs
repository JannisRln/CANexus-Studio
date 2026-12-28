//! Compact, immutable, generation-bound signal index.
//!
//! The index stores a *template tree*: one node per variable, per member of
//! each discovered record and one element template per array dimension
//! group. Concrete array elements are virtual: `wheels[3].speed` is the
//! element template `wheels[]` instantiated with ordinal 3 plus its member
//! `speed`. All per-node data lives in struct-of-arrays vectors indexed by a
//! dense template number in preorder, and every string is interned once.
//!
//! A concrete signal is addressed by its [`SignalId`] ordinal: its position
//! in the preorder of the fully expanded hierarchy. Each template knows the
//! number of concrete rows of one instance of its subtree, so ordinals are
//! encoded and decoded in `O(depth · log width)` without expansion.

mod address;
mod build;
pub(crate) mod nav;

pub use address::{AddressMap, Located};
pub use build::{BuildOptions, IndexLimits, TemplateClass, TemplateFacts};
pub use nav::{Children, SignalKind, SignalMetadata, TypeCategory};

use crate::strings::{StringPool, Sym};
use crate::sync::{IndexGeneration, SignalId};
use crate::{EngineError, Result};
use std::time::Duration;

pub(crate) const NONE: u32 = u32::MAX;

/// Type category code of pointers.
pub(crate) const TYPE_POINTER: u8 = 7;

pub(crate) const KIND_ROOT: u8 = 0;
pub(crate) const KIND_MEMBER: u8 = 1;
pub(crate) const KIND_ELEMENT: u8 = 2;

pub(crate) const FLAG_EXPANDABLE: u8 = 1;
pub(crate) const FLAG_KEY: u8 = 2;
pub(crate) const FLAG_ADDRESS: u8 = 4;
pub(crate) const FLAG_SCALAR: u8 = 8;
pub(crate) const FLAG_READ_ONLY: u8 = 16;
pub(crate) const FLAG_ASCII: u8 = 32;
pub(crate) const FLAG_ARRAY: u8 = 64;
/// Function variable without a fixed address; set on all its templates.
pub(crate) const FLAG_LOCAL: u8 = 128;

/// Identity of the input an index was built from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceIdentity {
    /// SHA-256 of the complete ELF bytes.
    pub content_hash: [u8; 32],
    /// ELF length in bytes.
    pub length: u64,
    /// GNU build ID, if the ELF has a valid note. Informational only.
    pub build_id: Option<Vec<u8>>,
}

/// Interned display type of a template, with its structural facts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TypeInfo {
    pub(crate) name: Sym,
    /// [`crate::index::SignalKind`]-independent DWARF category code.
    pub(crate) kind: u8,
    pub(crate) encoding: u16,
    pub(crate) byte_size: u64,
    pub(crate) mask: u64,
}

/// Dimensions of one element template.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Shape {
    pub(crate) start: u32,
    pub(crate) rank: u8,
    pub(crate) count: u64,
}

/// Per-root identity facts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RootInfo {
    /// `a::b` scope prefix of the qualified path, or [`Sym::NONE`].
    pub(crate) scope: Sym,
    /// Compilation-unit name for selectors, or [`Sym::NONE`].
    pub(crate) unit: Sym,
    pub(crate) parts_start: u32,
    pub(crate) parts_len: u32,
}

/// Wall-clock durations of the index construction phases.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BuildTimings {
    /// ELF/DWARF catalog parsing, when performed by the engine.
    pub parse: Duration,
    /// Hierarchy discovery and template construction.
    pub walk: Duration,
    /// Masks, child tables, sorting and memory compaction.
    pub finalize: Duration,
}

/// Size and memory statistics of an index.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct IndexStatistics {
    /// Template nodes stored.
    pub templates: usize,
    /// Concrete signals represented, including virtual array elements.
    pub signals: u64,
    /// Root variables.
    pub roots: usize,
    /// Element templates (array dimension groups).
    pub arrays: usize,
    /// Distinct interned strings and their bytes.
    pub strings: usize,
    pub string_bytes: usize,
    /// Distinct interned types.
    pub types: usize,
    /// Heap bytes per component and in total (capacity based).
    pub node_bytes: usize,
    pub string_pool_bytes: usize,
    pub auxiliary_bytes: usize,
    pub total_bytes: usize,
    /// Bytes a naive one-`String`-per-path materialization would need for
    /// the paths alone (estimated from template path lengths).
    pub materialized_path_bytes_estimate: u128,
    /// False if discovery stopped at unsupported layouts, recursion or limits.
    pub complete: bool,
    pub timings: BuildTimings,
}

/// Immutable compact index of one firmware artifact. `Send + Sync`; share
/// it through `Arc`. Never mutated after construction or load.
#[derive(Debug)]
pub struct SignalIndex {
    pub(crate) generation: IndexGeneration,
    pub(crate) source: SourceIdentity,
    pub(crate) strings: StringPool,
    pub(crate) types: Vec<TypeInfo>,
    pub(crate) parent: Vec<u32>,
    pub(crate) name: Vec<Sym>,
    pub(crate) kind: Vec<u8>,
    pub(crate) flags: Vec<u8>,
    pub(crate) depth: Vec<u8>,
    pub(crate) ty: Vec<u32>,
    pub(crate) end: Vec<u32>,
    pub(crate) size: Vec<u64>,
    pub(crate) rel: Vec<u64>,
    pub(crate) address: Vec<u64>,
    pub(crate) shape: Vec<u32>,
    pub(crate) mask: Vec<u64>,
    pub(crate) subtree_mask: Vec<u64>,
    pub(crate) subtree_type_mask: Vec<u64>,
    pub(crate) subtree_flags: Vec<u8>,
    pub(crate) child_start: Vec<u32>,
    pub(crate) child_list: Vec<u32>,
    pub(crate) roots: Vec<u32>,
    pub(crate) root_info: Vec<RootInfo>,
    pub(crate) scope_parts: Vec<Sym>,
    pub(crate) shapes: Vec<Shape>,
    pub(crate) dims: Vec<u64>,
    pub(crate) strides: Vec<u64>,
    pub(crate) sorted_roots: Vec<u32>,
    pub(crate) total: u64,
    pub(crate) complete: bool,
    pub(crate) big_endian: bool,
    pub(crate) timings: BuildTimings,
    pub(crate) from_cache: bool,
}

impl SignalIndex {
    /// Generation of this instance.
    #[must_use]
    pub const fn generation(&self) -> IndexGeneration {
        self.generation
    }

    /// Identity of the artifact the index describes.
    #[must_use]
    pub const fn source(&self) -> &SourceIdentity {
        &self.source
    }

    /// Number of concrete signals, including virtual array elements.
    #[must_use]
    pub const fn signal_count(&self) -> u64 {
        self.total
    }

    /// False if discovery skipped unsupported, recursive or truncated
    /// layouts. An incomplete index cannot prove that a path is unique.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.complete
    }

    /// True if this instance was loaded from a persistent cache. Cached
    /// addresses are offline evidence only, never live ECU authority.
    #[must_use]
    pub const fn from_cache(&self) -> bool {
        self.from_cache
    }

    /// True for big-endian target artifacts.
    #[must_use]
    pub const fn big_endian(&self) -> bool {
        self.big_endian
    }

    /// Converts an ordinal of this generation into an identity.
    pub fn signal(&self, ordinal: u64) -> Result<SignalId> {
        if ordinal >= self.total {
            return Err(EngineError::UnknownSignal);
        }
        Ok(SignalId {
            generation: self.generation,
            ordinal,
        })
    }

    pub(crate) fn check(&self, id: SignalId) -> Result<u64> {
        if id.generation != self.generation {
            return Err(EngineError::StaleGeneration);
        }
        if id.ordinal >= self.total {
            return Err(EngineError::UnknownSignal);
        }
        Ok(id.ordinal)
    }

    pub(crate) fn template_count(&self) -> usize {
        self.parent.len()
    }

    pub(crate) fn children_of(&self, template: u32) -> &[u32] {
        let index = template as usize;
        let start = self.child_start[index] as usize;
        let end = self.child_start[index + 1] as usize;
        &self.child_list[start..end]
    }

    /// The element template of an array-typed template, if any.
    pub(crate) fn element_child(&self, template: u32) -> Option<u32> {
        match self.children_of(template) {
            [child] if self.kind[*child as usize] == KIND_ELEMENT => Some(*child),
            _ => None,
        }
    }

    pub(crate) fn shape_of(&self, element: u32) -> (Shape, &[u64], &[u64]) {
        let shape = self.shapes[self.shape[element as usize] as usize];
        let start = shape.start as usize;
        let end = start + usize::from(shape.rank);
        (shape, &self.dims[start..end], &self.strides[start..end])
    }

    pub(crate) fn root_index(&self, template: u32) -> usize {
        self.roots.partition_point(|&root| root < template) // roots are ascending
    }

    /// Writes the qualified path of a root template.
    pub(crate) fn write_root_path(&self, root_template: u32, out: &mut String) {
        let info = self.root_info[self.root_index(root_template)];
        if info.scope.is_some() {
            out.push_str(self.strings.get(info.scope));
            out.push_str("::");
        }
        out.push_str(self.strings.get(self.name[root_template as usize]));
    }

    /// What kind of type a template has.
    pub(crate) fn category(&self, template: u32) -> TypeCategory {
        let ty = &self.types[self.ty[template as usize] as usize];
        TypeCategory::from_code(ty.kind, ty.encoding)
    }

    /// Size of a template in bytes, if the firmware describes it.
    pub(crate) fn byte_size(&self, template: u32) -> Option<u64> {
        let size = self.types[self.ty[template as usize] as usize].byte_size;
        (size > 0).then_some(size)
    }

    /// True if a template is a pointer.
    pub(crate) fn is_pointer(&self, template: u32) -> bool {
        self.types[self.ty[template as usize] as usize].kind == TYPE_POINTER
    }

    /// Display type name of a template.
    pub(crate) fn type_name(&self, template: u32) -> &str {
        self.strings
            .get(self.types[self.ty[template as usize] as usize].name)
    }

    /// Per-template character-class masks (see [`crate::mask`]), for
    /// diagnostics and prefilter benchmarks.
    #[must_use]
    pub fn template_masks(&self) -> &[u64] {
        &self.mask
    }

    /// Interned strings of this index (names, scopes, units and types).
    #[must_use]
    pub const fn strings(&self) -> &StringPool {
        &self.strings
    }

    /// Size and memory statistics.
    #[must_use]
    pub fn statistics(&self) -> IndexStatistics {
        fn bytes<T>(v: &Vec<T>) -> usize {
            v.capacity() * std::mem::size_of::<T>()
        }
        let node_bytes = bytes(&self.parent)
            + bytes(&self.name)
            + bytes(&self.kind)
            + bytes(&self.flags)
            + bytes(&self.depth)
            + bytes(&self.ty)
            + bytes(&self.end)
            + bytes(&self.size)
            + bytes(&self.rel)
            + bytes(&self.address)
            + bytes(&self.shape)
            + bytes(&self.mask)
            + bytes(&self.subtree_mask)
            + bytes(&self.subtree_type_mask)
            + bytes(&self.subtree_flags)
            + bytes(&self.child_start)
            + bytes(&self.child_list);
        let auxiliary_bytes = bytes(&self.types)
            + bytes(&self.roots)
            + bytes(&self.root_info)
            + bytes(&self.scope_parts)
            + bytes(&self.shapes)
            + bytes(&self.dims)
            + bytes(&self.strides)
            + bytes(&self.sorted_roots);
        let string_pool_bytes = self.strings.heap_bytes();
        IndexStatistics {
            templates: self.template_count(),
            signals: self.total,
            roots: self.roots.len(),
            arrays: self.shapes.len(),
            strings: self.strings.len(),
            string_bytes: self.strings.byte_len(),
            types: self.types.len(),
            node_bytes,
            string_pool_bytes,
            auxiliary_bytes,
            total_bytes: node_bytes + string_pool_bytes + auxiliary_bytes,
            materialized_path_bytes_estimate: self.materialized_estimate(),
            complete: self.complete,
            timings: self.timings,
        }
    }

    fn materialized_estimate(&self) -> u128 {
        // Path length of each template times its number of instances, plus
        // a 24-byte String header per concrete path.
        let mut length = vec![0u64; self.template_count()];
        let mut instances = vec![0u128; self.template_count()];
        let mut total = 0u128;
        let mut path = String::new();
        for t in 0..self.template_count() {
            let parent = self.parent[t];
            let (base, count) = if parent == NONE {
                path.clear();
                self.write_root_path(t as u32, &mut path);
                (path.len() as u64, 1u128)
            } else {
                let p = parent as usize;
                match self.kind[t] {
                    KIND_ELEMENT => {
                        let (shape, dims, _) = self.shape_of(t as u32);
                        let digits: u64 = dims
                            .iter()
                            .map(|&d| 2 + u64::from(d.saturating_sub(1).max(1).ilog10() + 1))
                            .sum();
                        (length[p] + digits, instances[p] * u128::from(shape.count))
                    }
                    _ => (
                        length[p] + 1 + self.strings.get(self.name[t]).len() as u64,
                        instances[p],
                    ),
                }
            };
            length[t] = base;
            instances[t] = count;
            total += count * (u128::from(base) + 24);
        }
        total
    }
}
