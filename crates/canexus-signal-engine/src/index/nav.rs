//! Hierarchy navigation over virtual signals: ordinal decoding, paths,
//! children, ancestors, metadata and exact path lookup.

use super::*;
use canexus_firmware_debug::selector::{Step, SymbolKey};

/// Structural category of a signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignalKind {
    /// A named variable.
    Root,
    /// A record member.
    Member,
    /// An array element.
    Element,
}

/// What kind of type a signal has, for symbols and labels.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TypeCategory {
    /// The firmware does not say, or a type without a category here.
    #[default]
    Unknown,
    Boolean,
    /// Integers and characters.
    Integer,
    Float,
    Enumeration,
    /// `struct` or `class`.
    Structure,
    Union,
    Array,
    /// Pointer or reference.
    Pointer,
}

impl TypeCategory {
    /// Category of a debug information entry. `encoding` counts for base
    /// types only.
    #[must_use]
    pub fn of(node: &canexus_firmware_debug::dwarf::Node<'_>) -> Self {
        let encoding = match node.encoding {
            canexus_firmware_debug::dwarf::Fact::Value(value) => value,
            _ => 0,
        };
        Self::from_code(super::build::kind_code(node.kind), encoding)
    }

    pub(super) const fn from_code(kind: u8, encoding: u16) -> Self {
        match (kind, encoding) {
            // DW_ATE_boolean, DW_ATE_float, DW_ATE_signed to unsigned_char
            // and DW_ATE_UTF.
            (1, 0x02) => Self::Boolean,
            (1, 0x04) => Self::Float,
            (1, 0x05..=0x08 | 0x10) => Self::Integer,
            (2 | 3, _) => Self::Structure,
            (4, _) => Self::Union,
            (5, _) => Self::Array,
            (6, _) => Self::Enumeration,
            (TYPE_POINTER | 8, _) => Self::Pointer,
            _ => Self::Unknown,
        }
    }
}

/// Metadata of one concrete signal. Addresses are artifact-local ELF
/// candidates, never XCP addresses or access permission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignalMetadata {
    pub id: SignalId,
    pub kind: SignalKind,
    /// Qualified path, for example `ns::car.wheels[3].speed`.
    pub path: String,
    /// Byte offset of the leaf within `path`.
    pub leaf_start: usize,
    /// Display type without qualifiers. Typedefs are resolved, unless the
    /// type has no other name.
    pub type_name: String,
    pub category: TypeCategory,
    /// Size of the whole value, also of an array or structure.
    pub byte_size: Option<u64>,
    pub depth: usize,
    pub expandable: bool,
    /// Number of direct children (virtual elements included).
    pub child_count: u64,
    /// Static ELF address candidate, if reliably derivable.
    pub address: Option<u64>,
    /// Logical build-independent selector, if exact and valid.
    pub selector: Option<SymbolKey>,
    /// Compilation unit of the root variable, if known.
    pub unit: Option<String>,
    pub scalar: bool,
    pub read_only: bool,
    pub pointer: bool,
    /// Declared inside a function and without a fixed address. A `static`
    /// function variable has one and is not local in this sense.
    pub local: bool,
    /// Parent signal, if any.
    pub parent: Option<SignalId>,
}

impl SignalMetadata {
    /// The leaf label, a suffix of the path.
    #[must_use]
    pub fn leaf(&self) -> &str {
        &self.path[self.leaf_start..]
    }
}

/// One step of a decoded concrete position: a template and, for element
/// templates, the linear element index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Step0 {
    pub(crate) template: u32,
    pub(crate) linear: u64,
}

pub(crate) fn push_decimal(out: &mut String, mut value: u64) {
    let mut buffer = [0u8; 20];
    let mut at = buffer.len();
    loop {
        at -= 1;
        buffer[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    // The buffer holds ASCII digits only.
    out.push_str(std::str::from_utf8(&buffer[at..]).unwrap_or("0"));
}

/// Decomposes a linear element index into row-major ordinals.
pub(crate) fn ordinals(dims: &[u64], mut linear: u64, out: &mut [u64]) {
    for (slot, &dim) in out.iter_mut().zip(dims).rev() {
        *slot = linear % dim;
        linear /= dim;
    }
}

impl SignalIndex {
    /// Decodes an ordinal into its chain of templates from the root.
    pub(crate) fn decode(&self, ordinal: u64, chain: &mut Vec<Step0>) -> Result<()> {
        chain.clear();
        if ordinal >= self.total {
            return Err(EngineError::UnknownSignal);
        }
        let r = self
            .roots
            .partition_point(|&root| self.rel[root as usize] <= ordinal)
            .checked_sub(1)
            .ok_or(EngineError::UnknownSignal)?;
        let mut template = self.roots[r];
        let mut rest = ordinal - self.rel[template as usize];
        chain.push(Step0 {
            template,
            linear: 0,
        });
        while rest > 0 {
            rest -= 1;
            if let Some(element) = self.element_child(template) {
                let size = self.size[element as usize];
                let linear = rest / size;
                rest %= size;
                template = element;
                chain.push(Step0 { template, linear });
            } else {
                let children = self.children_of(template);
                let at = children
                    .partition_point(|&c| self.rel[c as usize] - 1 <= rest)
                    .checked_sub(1)
                    .ok_or(EngineError::UnknownSignal)?;
                template = children[at];
                rest -= self.rel[template as usize] - 1;
                chain.push(Step0 {
                    template,
                    linear: 0,
                });
            }
        }
        Ok(())
    }

    /// Encodes a chain into its ordinal.
    pub(crate) fn encode(&self, chain: &[Step0]) -> u64 {
        let mut ordinal = 0u64;
        for step in chain {
            let t = step.template as usize;
            ordinal += if self.kind[t] == KIND_ELEMENT {
                1 + step.linear * self.size[t]
            } else {
                self.rel[t]
            };
        }
        ordinal
    }

    /// Writes the path of a decoded chain and returns the leaf start.
    pub(crate) fn write_chain(&self, chain: &[Step0], out: &mut String) -> usize {
        self.write_chain_mode(chain, out, false)
    }

    pub(crate) fn write_chain_mode(
        &self,
        chain: &[Step0],
        out: &mut String,
        generic: bool,
    ) -> usize {
        out.clear();
        let mut leaf_start = 0;
        let mut scratch = [0u64; 32];
        for step in chain {
            let t = step.template as usize;
            match self.kind[t] {
                KIND_ROOT => {
                    self.write_root_path(step.template, out);
                    leaf_start = out.len() - self.strings.get(self.name[t]).len();
                }
                KIND_MEMBER => {
                    out.push('.');
                    leaf_start = out.len();
                    out.push_str(self.strings.get(self.name[t]));
                }
                _ => {
                    let (shape, dims, _) = self.shape_of(step.template);
                    let ords = &mut scratch[..usize::from(shape.rank)];
                    ordinals(dims, step.linear, ords);
                    for &ordinal in ords.iter() {
                        out.push('[');
                        if generic {
                            out.push('*');
                        } else {
                            push_decimal(out, ordinal);
                        }
                        out.push(']');
                    }
                }
            }
        }
        leaf_start
    }

    /// Address of a decoded chain, if the template has a static address.
    pub(crate) fn chain_address(&self, chain: &[Step0]) -> Option<u64> {
        let last = chain.last()?.template as usize;
        if self.flags[last] & FLAG_ADDRESS == 0 {
            return None;
        }
        let mut address = self.address[last];
        let mut scratch = [0u64; 32];
        for step in chain {
            if self.kind[step.template as usize] == KIND_ELEMENT {
                let (shape, dims, strides) = self.shape_of(step.template);
                let ords = &mut scratch[..usize::from(shape.rank)];
                ordinals(dims, step.linear, ords);
                for (o, s) in ords.iter().zip(strides) {
                    address = address.wrapping_add(o.wrapping_mul(*s));
                }
            }
        }
        Some(address)
    }

    fn chain_selector(&self, chain: &[Step0]) -> Option<SymbolKey> {
        let last = chain.last()?.template as usize;
        if self.flags[last] & FLAG_KEY == 0 {
            return None;
        }
        let root = chain.first()?.template;
        let info = self.root_info[self.root_index(root)];
        let start = info.parts_start as usize;
        let scope = self.scope_parts[start..start + info.parts_len as usize]
            .iter()
            .map(|&sym| self.strings.get(sym).to_owned())
            .collect();
        let mut steps = Vec::with_capacity(chain.len() - 1);
        for step in &chain[1..] {
            let t = step.template as usize;
            if self.kind[t] == KIND_ELEMENT {
                let (shape, dims, _) = self.shape_of(step.template);
                let mut ords = vec![0u64; usize::from(shape.rank)];
                ordinals(dims, step.linear, &mut ords);
                steps.push(Step::Element { ordinals: ords });
            } else {
                steps.push(Step::Member {
                    name: self.strings.get(self.name[t]).to_owned(),
                });
            }
        }
        Some(SymbolKey {
            root: self.strings.get(self.name[root as usize]).to_owned(),
            unit: info
                .unit
                .is_some()
                .then(|| self.strings.get(info.unit).to_owned()),
            scope: Some(scope),
            steps,
        })
    }

    fn child_count_of(&self, template: u32) -> u64 {
        match self.element_child(template) {
            Some(element) => self.shape_of(element).0.count,
            None => self.children_of(template).len() as u64,
        }
    }

    /// Full metadata of one signal.
    pub fn metadata(&self, id: SignalId) -> Result<SignalMetadata> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        let mut path = String::new();
        let leaf_start = self.write_chain(&chain, &mut path);
        let last = chain.last().ok_or(EngineError::UnknownSignal)?.template;
        let t = last as usize;
        let root = chain[0].template;
        let info = self.root_info[self.root_index(root)];
        let parent = (chain.len() > 1).then(|| SignalId {
            generation: self.generation,
            ordinal: self.encode(&chain[..chain.len() - 1]),
        });
        Ok(SignalMetadata {
            id,
            kind: match self.kind[t] {
                KIND_ROOT => SignalKind::Root,
                KIND_MEMBER => SignalKind::Member,
                _ => SignalKind::Element,
            },
            path,
            leaf_start,
            type_name: self.type_name(last).to_owned(),
            category: self.category(last),
            byte_size: self.byte_size(last),
            depth: usize::from(self.depth[t]),
            expandable: self.flags[t] & FLAG_EXPANDABLE != 0,
            child_count: self.child_count_of(last),
            address: self.chain_address(&chain),
            selector: self.chain_selector(&chain),
            unit: info
                .unit
                .is_some()
                .then(|| self.strings.get(info.unit).to_owned()),
            scalar: self.flags[t] & FLAG_SCALAR != 0,
            read_only: self.flags[t] & FLAG_READ_ONLY != 0,
            pointer: self.is_pointer(last),
            local: self.flags[t] & FLAG_LOCAL != 0,
            parent,
        })
    }

    /// Qualified path of one signal.
    pub fn path(&self, id: SignalId) -> Result<String> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        let mut path = String::new();
        self.write_chain(&chain, &mut path);
        Ok(path)
    }

    /// Generic path and leaf offset, with one wildcard per array dimension.
    pub fn generic_path(&self, id: SignalId) -> Result<(String, usize)> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        let mut path = String::new();
        let leaf = self.write_chain_mode(&chain, &mut path, true);
        Ok((path, leaf))
    }

    /// Bounds of every array dimension on a path, in selector order.
    pub fn array_dimensions(&self, id: SignalId) -> Result<Vec<u64>> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        let mut dimensions = Vec::new();
        for step in chain {
            if self.kind[step.template as usize] == KIND_ELEMENT {
                let (_, dims, _) = self.shape_of(step.template);
                dimensions.extend_from_slice(dims);
            }
        }
        Ok(dimensions)
    }

    /// Zero-based array ordinals of a concrete signal, in the order of
    /// [`Self::array_dimensions`].
    pub fn array_indices(&self, id: SignalId) -> Result<Vec<u64>> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        let mut indices = Vec::new();
        for step in chain {
            if self.kind[step.template as usize] == KIND_ELEMENT {
                let (_, dims, _) = self.shape_of(step.template);
                let start = indices.len();
                indices.resize(start + dims.len(), 0);
                ordinals(dims, step.linear, &mut indices[start..]);
            }
        }
        Ok(indices)
    }

    /// Instantiate the same definition at explicit zero-based array ordinals.
    /// No concrete elements are enumerated and every bound is checked.
    pub fn instantiate(&self, id: SignalId, indices: &[u64]) -> Result<SignalId> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        let mut remaining = indices;
        for step in &mut chain {
            if self.kind[step.template as usize] != KIND_ELEMENT {
                continue;
            }
            let (_, dims, _) = self.shape_of(step.template);
            if remaining.len() < dims.len() {
                return Err(EngineError::InvalidQuery("Missing array indices".into()));
            }
            let (selected, rest) = remaining.split_at(dims.len());
            remaining = rest;
            let mut linear = 0u64;
            for (&index, &length) in selected.iter().zip(dims) {
                if index >= length {
                    return Err(EngineError::InvalidQuery(
                        "Array index out of bounds".into(),
                    ));
                }
                linear = linear
                    .checked_mul(length)
                    .and_then(|offset| offset.checked_add(index))
                    .ok_or(EngineError::UnknownSignal)?;
            }
            step.linear = linear;
        }
        if !remaining.is_empty() {
            return Err(EngineError::InvalidQuery("Too many array indices".into()));
        }
        self.signal(self.encode(&chain))
    }

    /// Parent of a signal, or `None` for a root.
    pub fn parent(&self, id: SignalId) -> Result<Option<SignalId>> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        Ok((chain.len() > 1).then(|| SignalId {
            generation: self.generation,
            ordinal: self.encode(&chain[..chain.len() - 1]),
        }))
    }

    /// Ancestors from the root down to the direct parent.
    pub fn ancestors(&self, id: SignalId) -> Result<Vec<SignalId>> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        Ok((1..chain.len())
            .map(|len| SignalId {
                generation: self.generation,
                ordinal: self.encode(&chain[..len]),
            })
            .collect())
    }

    /// Root signals in DWARF order.
    pub fn roots(&self) -> impl Iterator<Item = SignalId> + '_ {
        self.roots.iter().map(|&root| SignalId {
            generation: self.generation,
            ordinal: self.rel[root as usize],
        })
    }

    /// Lazy direct children; array elements are produced on demand.
    pub fn children(&self, id: SignalId) -> Result<Children<'_>> {
        let ordinal = self.check(id)?;
        let mut chain = Vec::new();
        self.decode(ordinal, &mut chain)?;
        let template = chain.last().ok_or(EngineError::UnknownSignal)?.template;
        Ok(Children {
            index: self,
            base: ordinal,
            template,
            next: 0,
            count: self.child_count_of(template),
        })
    }

    /// All signals whose qualified path equals `path` exactly, in ordinal
    /// order. More than one result means the path is ambiguous. Uses the
    /// sorted root table and child lookups; nothing is expanded.
    #[must_use]
    pub fn find_path(&self, path: &str) -> Vec<SignalId> {
        let mut found = Vec::new();
        let mut chain = Vec::new();
        for (boundary, _) in path
            .char_indices()
            .filter(|&(_, c)| c == '.' || c == '[')
            .chain(std::iter::once((path.len(), ' ')))
        {
            let head = &path[..boundary];
            let start = self.sorted_roots.partition_point(|&r| {
                let mut p = String::new();
                self.write_root_path(self.roots[r as usize], &mut p);
                p.as_str() < head
            });
            for &r in &self.sorted_roots[start..] {
                let root = self.roots[r as usize];
                let mut p = String::new();
                self.write_root_path(root, &mut p);
                if p != head {
                    break;
                }
                chain.clear();
                chain.push(Step0 {
                    template: root,
                    linear: 0,
                });
                self.find_rest(&path[boundary..], &mut chain, &mut found);
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    fn find_rest(&self, rest: &str, chain: &mut Vec<Step0>, found: &mut Vec<SignalId>) {
        if rest.is_empty() {
            found.push(SignalId {
                generation: self.generation,
                ordinal: self.encode(chain),
            });
            return;
        }
        let Some(template) = chain.last().map(|s| s.template) else {
            return;
        };
        if let Some(element) = self.element_child(template) {
            let (shape, dims, _) = self.shape_of(element);
            let mut remaining = rest;
            let mut linear = 0u64;
            for &dim in dims {
                let Some(body) = remaining.strip_prefix('[') else {
                    return;
                };
                let Some(close) = body.find(']') else { return };
                let digits = &body[..close];
                if digits.is_empty()
                    || !digits.bytes().all(|b| b.is_ascii_digit())
                    || (digits.len() > 1 && digits.starts_with('0'))
                {
                    return;
                }
                let Ok(value) = digits.parse::<u64>() else {
                    return;
                };
                if value >= dim {
                    return;
                }
                linear = linear * dim + value;
                remaining = &body[close + 1..];
            }
            debug_assert!(linear < shape.count);
            chain.push(Step0 {
                template: element,
                linear,
            });
            self.find_rest(remaining, chain, found);
            chain.pop();
            return;
        }
        let Some(body) = rest.strip_prefix('.') else {
            return;
        };
        for &child in self.children_of(template) {
            let name = self.strings.get(self.name[child as usize]);
            if let Some(after) = body.strip_prefix(name) {
                if after.is_empty() || after.starts_with('.') || after.starts_with('[') {
                    chain.push(Step0 {
                        template: child,
                        linear: 0,
                    });
                    self.find_rest(after, chain, found);
                    chain.pop();
                }
            }
        }
    }
}

/// Lazy iterator over the direct children of one signal.
#[derive(Debug)]
pub struct Children<'a> {
    index: &'a SignalIndex,
    base: u64,
    template: u32,
    next: u64,
    count: u64,
}

impl Iterator for Children<'_> {
    type Item = SignalId;

    fn next(&mut self) -> Option<SignalId> {
        if self.next >= self.count {
            return None;
        }
        let i = self.next;
        self.next += 1;
        let ix = self.index;
        let ordinal = match ix.element_child(self.template) {
            Some(element) => self.base + 1 + i * ix.size[element as usize],
            None => {
                let child = ix.children_of(self.template)[i as usize];
                self.base + ix.rel[child as usize]
            }
        };
        Some(SignalId {
            generation: ix.generation,
            ordinal,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = usize::try_from(self.count - self.next).unwrap_or(usize::MAX);
        (left, Some(left))
    }
}
