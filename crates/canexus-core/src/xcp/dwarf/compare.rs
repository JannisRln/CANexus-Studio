//! Compare selected logical symbols in two immutable ELF/DWARF catalogs.
//!
//! Equality here is restricted to the supported, recorded target-layout
//! facts, not source-level ABI equivalence, ECU identity or TX permission.
//! No address, DIE offset or host ABI is used as a type identity.

/// Ordered, streaming comparison of discovered variable identities.
pub mod catalog;

use super::{
    dimension_length, is_declaration, member_start, size, wide_number, Catalog, DieId, Fact, Kind,
    Location, Node,
};
use crate::xcp::{
    metadata::{self, ResolutionError, Resolved, SymbolKey},
    scalar::Codec,
    ByteOrder,
};
use canexus_firmware_debug::types::BitSlice;

/// Absolute work bound per artifact and per selected symbol.
pub const MAX_NODES: usize = 16_384;
/// Absolute depth bound, including nested array and member types.
pub const MAX_DEPTH: usize = 64;

/// Caller-selected comparison budget. Invalid budgets fail closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Counts examined types, qualifiers, members and dimensions.
    pub max_nodes: usize,
    /// Maximum nested type depth (root is depth zero).
    pub max_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_nodes: 4096,
            max_depth: 32,
        }
    }
}

/// Facts for a resolved selection, not an XCP address or runtime binding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BindingFacts {
    pub address_candidate: u64,
    pub root_address_candidate: u64,
    pub byte_size: u64,
    pub byte_order: ByteOrder,
    pub const_qualified: bool,
    pub kind: Kind,
    /// Place of a bitfield in `byte_size` bytes.
    pub bits: Option<BitSlice>,
}

impl BindingFacts {
    fn from_resolved(resolved: &Resolved<'_, '_>) -> Self {
        // The resolver only returns static, in-range addresses.
        let Location::StaticCandidate(root_address_candidate) = resolved.root().location else {
            unreachable!("resolved root has no static address")
        };
        Self {
            address_candidate: resolved.address_candidate(),
            root_address_candidate,
            byte_size: resolved.byte_size(),
            byte_order: resolved.byte_order(),
            const_qualified: resolved.read_only(),
            kind: resolved.ty().kind,
            bits: resolved.bits(),
        }
    }

    /// Byte offset of the selected object within its root variable.
    #[must_use]
    pub const fn root_offset(self) -> u64 {
        self.address_candidate - self.root_address_candidate
    }
}

/// Why a complete supported layout could not be established.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutError {
    InvalidBudget,
    LimitExceeded,
    Unsupported,
    InvalidLayout,
    AllocationFailed,
}

/// Classification of the selected object, not the complete firmware build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Address and supported layout facts are equal.
    Unchanged,
    /// Only the root/selected address changed; supported layout facts agree.
    AddressOnly,
    /// A known representation, type, member, array or relative offset changed.
    TypeOrLayoutChanged,
    /// An unqualified selector moved to a different named root context.
    ContextChanged,
    /// At least one selector did not resolve; inspect both side results.
    Unresolved,
    /// Unsupported or unknown facts prevent a reliable equality claim.
    Indeterminate {
        before: Option<LayoutError>,
        after: Option<LayoutError>,
    },
}

/// Both independent resolution results and the comparison classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Comparison {
    pub before: Result<BindingFacts, ResolutionError>,
    pub after: Result<BindingFacts, ResolutionError>,
    pub outcome: Outcome,
}

/// Resolves the same logical selector separately against both builds.
///
/// The comparison ignores artifact-local DIE offsets and typedef aliases.
/// It compares byte order, const qualification, relative offset and the
/// supported selected type graph, including named byte-addressable members
/// and packed array bounds/ordering. Explicit integral enums, modern bitfield
/// layouts and statically described pointer type graphs are compared without
/// accessing memory. Unsupported layouts remain inconclusive.
/// The containing object outside a selected member/element is not compared.
/// Run this on a resource worker, not a capture thread.
#[must_use]
pub fn compare(
    before: &Catalog<'_>,
    after: &Catalog<'_>,
    selector: &SymbolKey,
    limits: Limits,
) -> Comparison {
    let a = metadata::resolve(before, selector);
    let b = metadata::resolve(after, selector);
    let mut budget = WalkBudget {
        limits,
        remaining: limits.max_nodes.saturating_mul(2),
    };
    compare_results(before, after, a, b, &mut budget)
}

struct WalkBudget {
    limits: Limits,
    remaining: usize,
}

fn compare_results(
    before: &Catalog<'_>,
    after: &Catalog<'_>,
    a: Result<Resolved<'_, '_>, ResolutionError>,
    b: Result<Resolved<'_, '_>, ResolutionError>,
    budget: &mut WalkBudget,
) -> Comparison {
    let a_facts = a.as_ref().map(BindingFacts::from_resolved).map_err(|e| *e);
    let b_facts = b.as_ref().map(BindingFacts::from_resolved).map_err(|e| *e);
    let outcome = match (&a, &b, a_facts, b_facts) {
        (Ok(a), Ok(b), Ok(af), Ok(bf)) => compare_resolved(before, after, a, b, af, bf, budget),
        _ => Outcome::Unresolved,
    };
    Comparison {
        before: a_facts,
        after: b_facts,
        outcome,
    }
}

/// Bytes of the selected type. A bitfield is read as fewer bytes.
fn type_size(catalog: &Catalog<'_>, resolved: &Resolved<'_, '_>) -> u64 {
    match resolved.bits() {
        Some(_) => catalog
            .type_byte_size(resolved.selected_type())
            .unwrap_or_default(),
        None => resolved.byte_size(),
    }
}

fn compare_resolved(
    before: &Catalog<'_>,
    after: &Catalog<'_>,
    a: &Resolved<'_, '_>,
    b: &Resolved<'_, '_>,
    af: BindingFacts,
    bf: BindingFacts,
    budget: &mut WalkBudget,
) -> Outcome {
    let limits = budget.limits;
    if limits.max_nodes == 0 || limits.max_nodes > MAX_NODES || limits.max_depth > MAX_DEPTH {
        return Outcome::Indeterminate {
            before: Some(LayoutError::InvalidBudget),
            after: Some(LayoutError::InvalidBudget),
        };
    }
    if af.byte_size != bf.byte_size
        || af.byte_order != bf.byte_order
        || af.const_qualified != bf.const_qualified
        || af.kind != bf.kind
        || af.bits != bf.bits
        || af.root_offset() != bf.root_offset()
    {
        return Outcome::TypeOrLayoutChanged;
    }
    let a_context = context(before, a.root());
    let b_context = context(after, b.root());
    match (&a_context, &b_context) {
        (Ok(a), Ok(b)) if a != b => return Outcome::ContextChanged,
        (Ok(_), Ok(_)) => {}
        _ => {
            return Outcome::Indeterminate {
                before: a_context.err(),
                after: b_context.err(),
            };
        }
    }
    let left = signature(before, a.selected_type(), budget, type_size(before, a));
    let right = signature(after, b.selected_type(), budget, type_size(after, b));
    match (left, right) {
        (Ok(a), Ok(b)) if a != b => Outcome::TypeOrLayoutChanged,
        (Ok(_), Ok(_)) if af.address_candidate != bf.address_candidate => Outcome::AddressOnly,
        (Ok(_), Ok(_)) => Outcome::Unchanged,
        (a, b) => Outcome::Indeterminate {
            before: a.err(),
            after: b.err(),
        },
    }
}

// Compare the actual named ancestor context, not a root name alone. An
// unnamed scope cannot establish identity across two different builds.
fn context<'a>(
    catalog: &Catalog<'a>,
    node: &Node<'a>,
) -> Result<Vec<(Kind, &'a [u8])>, LayoutError> {
    let mut parent = node.parent;
    let mut result = Vec::new();
    for _ in 0..=128 {
        let ancestor = parent
            .and_then(|id| catalog.get(id))
            .ok_or(LayoutError::Unsupported)?;
        let name = ancestor.name.ok_or(LayoutError::Unsupported)?;
        result
            .try_reserve(1)
            .map_err(|_| LayoutError::AllocationFailed)?;
        result.push((ancestor.kind, name));
        if ancestor.kind == Kind::CompilationUnit && ancestor.parent.is_none() {
            return Ok(result);
        }
        parent = ancestor.parent;
    }
    Err(LayoutError::LimitExceeded)
}

// A canonical, bounded sequence of borrowed names and normalized target
// facts. Member order in the debug stream is not structural identity.
#[derive(Debug, Eq, PartialEq)]
enum Token<'a> {
    Type {
        kind: Kind,
        name: Option<&'a [u8]>,
        qualifiers: u8,
    },
    Size(u64),
    Encoding(u16),
    Member {
        name: &'a [u8],
        offset: u64,
    },
    Bitfield {
        name: &'a [u8],
        bit_offset: u64,
        bit_size: u64,
    },
    Enumerator {
        name: &'a [u8],
        value: i128,
    },
    BackReference {
        distance: usize,
        qualifiers: u8,
    },
    Dimension {
        lower: i128,
        count: u64,
    },
    Order(u16),
    End,
}

struct Builder<'catalog, 'elf> {
    catalog: &'catalog Catalog<'elf>,
    remaining: usize,
    max_depth: usize,
    tokens: Vec<Token<'elf>>,
    active: Vec<(DieId, usize)>,
    indirections: usize,
}

fn signature<'a>(
    catalog: &Catalog<'a>,
    id: DieId,
    budget: &mut WalkBudget,
    expected_size: u64,
) -> Result<Vec<Token<'a>>, LayoutError> {
    let allowed = budget.limits.max_nodes.min(budget.remaining);
    if allowed == 0 {
        return Err(LayoutError::LimitExceeded);
    }
    let mut builder = Builder {
        catalog,
        remaining: allowed,
        max_depth: budget.limits.max_depth,
        tokens: Vec::new(),
        active: Vec::new(),
        indirections: 0,
    };
    let result = builder.visit(id, 0);
    budget.remaining -= allowed - builder.remaining;
    if result? != expected_size {
        return Err(LayoutError::InvalidLayout);
    }
    Ok(builder.tokens)
}

fn common(node: &Node<'_>) -> Result<(), LayoutError> {
    if is_declaration(node)
        || node.address_class != Fact::Missing
        || node.endianity != Fact::Missing
    {
        return Err(LayoutError::Unsupported);
    }
    Ok(())
}

fn ordinary(node: &Node<'_>) -> Result<(), LayoutError> {
    common(node)?;
    if node.bit_size != Fact::Missing
        || node.data_bit_offset != Fact::Missing
        || node.legacy_bit_offset != Fact::Missing
    {
        return Err(LayoutError::Unsupported);
    }
    Ok(())
}

fn reference(node: &Node<'_>) -> Result<DieId, LayoutError> {
    match node.type_ref {
        Fact::Value(id) => Ok(id),
        _ => Err(LayoutError::Unsupported),
    }
}

fn fixed_size(node: &Node<'_>) -> Result<u64, LayoutError> {
    size(node).map_err(|_| LayoutError::InvalidLayout)
}

impl<'elf> Builder<'_, 'elf> {
    fn consume(&mut self) -> Result<(), LayoutError> {
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or(LayoutError::LimitExceeded)?;
        Ok(())
    }

    fn emit(&mut self, token: Token<'elf>) -> Result<(), LayoutError> {
        self.tokens
            .try_reserve(1)
            .map_err(|_| LayoutError::AllocationFailed)?;
        self.tokens.push(token);
        Ok(())
    }

    fn visit(&mut self, mut id: DieId, depth: usize) -> Result<u64, LayoutError> {
        if depth > self.max_depth {
            return Err(LayoutError::LimitExceeded);
        }
        let mut qualifiers = 0;
        // A cycle in an alias chain exhausts the same finite work budget.
        let node = loop {
            self.consume()?;
            let node = self.catalog.get(id).ok_or(LayoutError::InvalidLayout)?;
            ordinary(node)?;
            match node.kind {
                Kind::Typedef => {}
                Kind::Const => qualifiers |= 1,
                Kind::Volatile => qualifiers |= 2,
                Kind::Restrict => qualifiers |= 4,
                _ => break node,
            }
            if node.byte_size != Fact::Missing || self.catalog.children(node.id).next().is_some() {
                return Err(LayoutError::Unsupported);
            }
            id = reference(node)?;
        };
        // Only a cycle that crosses a pointer edge is a supported recursive
        // type. Encode the relative active-graph edge, never a build DIE ID.
        if let Some(position) = self.active.iter().position(|(id, _)| *id == node.id) {
            if self.indirections == self.active[position].1 {
                return Err(LayoutError::InvalidLayout);
            }
            self.emit(Token::BackReference {
                distance: self.active.len() - position,
                qualifiers,
            })?;
            return fixed_size(node);
        }
        self.active
            .try_reserve(1)
            .map_err(|_| LayoutError::AllocationFailed)?;
        self.active.push((node.id, self.indirections));
        self.emit(Token::Type {
            kind: node.kind,
            name: node.name,
            qualifiers,
        })?;
        let bytes = match node.kind {
            Kind::BaseType => self.base(node)?,
            Kind::Structure | Kind::Union => self.aggregate(node, depth)?,
            Kind::Array => self.array(node, depth)?,
            Kind::Enumeration => self.enumeration(node, depth)?,
            Kind::Pointer => self.pointer(node, depth)?,
            _ => return Err(LayoutError::Unsupported),
        };
        self.active.pop();
        self.emit(Token::Size(bytes))?;
        self.emit(Token::End)?;
        Ok(bytes)
    }

    fn base(&mut self, node: &Node<'elf>) -> Result<u64, LayoutError> {
        if node.type_ref != Fact::Missing
            || self.catalog.children(node.id).next().is_some()
            || node.bit_stride != Fact::Missing
            || node.byte_stride != Fact::Missing
        {
            return Err(LayoutError::Unsupported);
        }
        let bytes = fixed_size(node)?;
        let Fact::Value(encoding) = node.encoding else {
            return Err(LayoutError::Unsupported);
        };
        // Restrict equality to encodings with a supported scalar storage
        // profile. This is not a float/boolean runtime representation proof.
        Codec::from_dwarf_base(encoding, bytes, self.catalog.byte_order())
            .map_err(|_| LayoutError::Unsupported)?;
        self.emit(Token::Encoding(encoding))?;
        Ok(bytes)
    }

    fn aggregate(&mut self, node: &Node<'elf>, depth: usize) -> Result<u64, LayoutError> {
        if node.type_ref != Fact::Missing
            || node.byte_stride != Fact::Missing
            || node.bit_stride != Fact::Missing
        {
            return Err(LayoutError::Unsupported);
        }
        let bytes = fixed_size(node)?;
        let mut members = Vec::new();
        for member in self.catalog.children(node.id) {
            self.consume()?;
            if member.kind != Kind::Member || member.name.is_none() {
                return Err(LayoutError::Unsupported);
            }
            members
                .try_reserve(1)
                .map_err(|_| LayoutError::AllocationFailed)?;
            members.push(member);
        }
        if members.is_empty() {
            return Err(LayoutError::Unsupported);
        }
        members.sort_unstable_by_key(|member| member.name);
        let mut previous = None;
        for member in members {
            common(member)?;
            let name = member.name.ok_or(LayoutError::Unsupported)?;
            if previous == Some(name) {
                return Err(LayoutError::InvalidLayout);
            }
            previous = Some(name);
            if member.bit_stride != Fact::Missing
                || member.byte_stride != Fact::Missing
                || self.catalog.children(member.id).next().is_some()
            {
                return Err(LayoutError::Unsupported);
            }
            if member.bit_size != Fact::Missing
                || member.data_bit_offset != Fact::Missing
                || member.legacy_bit_offset != Fact::Missing
            {
                self.bitfield(member, name, bytes, depth)?;
                continue;
            }
            let Fact::Value(offset) = member_start(node, member) else {
                return Err(LayoutError::Unsupported);
            };
            let offset = offset.nonnegative().ok_or(LayoutError::InvalidLayout)?;
            self.emit(Token::Member { name, offset })?;
            let member_bytes = self.visit(reference(member)?, depth + 1)?;
            if member.byte_size != Fact::Missing
                && !matches!(member.byte_size, Fact::Value(n) if n.nonnegative() == Some(member_bytes))
            {
                return Err(LayoutError::InvalidLayout);
            }
            if !offset
                .checked_add(member_bytes)
                .is_some_and(|end| end <= bytes)
            {
                return Err(LayoutError::InvalidLayout);
            }
        }
        Ok(bytes)
    }

    // Only explicit DW_AT_data_bit_offset is interpreted. Legacy
    // endian-dependent DW_AT_bit_offset and mixed offsets stay unsupported.
    fn bitfield(
        &mut self,
        member: &Node<'elf>,
        name: &'elf [u8],
        owner_bytes: u64,
        depth: usize,
    ) -> Result<(), LayoutError> {
        if member.member_offset != Fact::Missing || member.legacy_bit_offset != Fact::Missing {
            return Err(LayoutError::Unsupported);
        }
        let (Fact::Value(width), Fact::Value(offset)) = (member.bit_size, member.data_bit_offset)
        else {
            return Err(LayoutError::Unsupported);
        };
        let bit_size = width.nonnegative().ok_or(LayoutError::InvalidLayout)?;
        let bit_offset = offset.nonnegative().ok_or(LayoutError::InvalidLayout)?;
        let id = reference(member)?;
        let base = self
            .catalog
            .underlying_type(id)
            .map_err(|_| LayoutError::Unsupported)?;
        if base.kind != Kind::BaseType || !matches!(base.encoding, Fact::Value(5..=8)) {
            return Err(LayoutError::Unsupported);
        }
        self.emit(Token::Bitfield {
            name,
            bit_offset,
            bit_size,
        })?;
        let bytes = self.visit(id, depth + 1)?;
        if member.byte_size != Fact::Missing
            && !matches!(member.byte_size, Fact::Value(n) if n.nonnegative() == Some(bytes))
        {
            return Err(LayoutError::InvalidLayout);
        }
        if bit_size == 0
            || u128::from(bit_size) > u128::from(bytes) * 8
            || u128::from(bit_offset) + u128::from(bit_size) > u128::from(owner_bytes) * 8
        {
            return Err(LayoutError::InvalidLayout);
        }
        Ok(())
    }

    fn enumeration(&mut self, node: &Node<'elf>, depth: usize) -> Result<u64, LayoutError> {
        let bytes = fixed_size(node)?;
        let id = reference(node)?;
        let base = self
            .catalog
            .underlying_type(id)
            .map_err(|_| LayoutError::Unsupported)?;
        let signed = match base.encoding {
            Fact::Value(5 | 6) if base.kind == Kind::BaseType => true,
            Fact::Value(7 | 8) if base.kind == Kind::BaseType => false,
            _ => return Err(LayoutError::Unsupported),
        };
        if node.encoding != Fact::Missing && node.encoding != base.encoding {
            return Err(LayoutError::Unsupported);
        }
        if self.visit(id, depth + 1)? != bytes || !matches!(bytes, 1 | 2 | 4 | 8) {
            return Err(LayoutError::InvalidLayout);
        }
        let bits = bytes * 8;
        let (minimum, maximum) = if signed {
            let bound = 1i128 << (bits - 1);
            (-bound, bound - 1)
        } else {
            (0, (1i128 << bits) - 1)
        };
        let mut values = Vec::new();
        for entry in self.catalog.children(node.id) {
            self.consume()?;
            ordinary(entry)?;
            if entry.kind != Kind::Enumerator
                || entry.type_ref != Fact::Missing
                || self.catalog.children(entry.id).next().is_some()
            {
                return Err(LayoutError::Unsupported);
            }
            let name = entry.name.ok_or(LayoutError::Unsupported)?;
            let Fact::Value(value) = entry.constant else {
                return Err(LayoutError::Unsupported);
            };
            let value = wide_number(value);
            if !(minimum..=maximum).contains(&value) {
                return Err(LayoutError::InvalidLayout);
            }
            values
                .try_reserve(1)
                .map_err(|_| LayoutError::AllocationFailed)?;
            values.push((name, value));
        }
        if values.is_empty() {
            return Err(LayoutError::Unsupported);
        }
        values.sort_unstable_by_key(|(name, _)| *name);
        let mut previous = None;
        for (name, value) in values {
            if previous == Some(name) {
                return Err(LayoutError::InvalidLayout);
            }
            previous = Some(name);
            self.emit(Token::Enumerator { name, value })?;
        }
        Ok(bytes)
    }

    fn pointer(&mut self, node: &Node<'elf>, depth: usize) -> Result<u64, LayoutError> {
        let bytes = fixed_size(node)?;
        if !matches!(bytes, 1 | 2 | 4 | 8)
            || node.bit_stride != Fact::Missing
            || node.byte_stride != Fact::Missing
            || self.catalog.children(node.id).next().is_some()
        {
            return Err(LayoutError::Unsupported);
        }
        // Static graph traversal only: neither pointer value nor target
        // memory is read. Missing pointee information is inconclusive.
        let id = reference(node)?;
        self.indirections += 1;
        self.visit(id, depth + 1)?;
        self.indirections -= 1;
        Ok(bytes)
    }

    fn array(&mut self, node: &Node<'elf>, depth: usize) -> Result<u64, LayoutError> {
        if node.bit_stride != Fact::Missing {
            return Err(LayoutError::Unsupported);
        }
        let c_language = self
            .catalog
            .c_language(node)
            .map_err(|_| LayoutError::Unsupported)?;
        let mut elements = 1u64;
        let mut dimensions = 0;
        for dimension in self.catalog.children(node.id) {
            self.consume()?;
            if dimension.kind != Kind::Subrange
                || dimension.bit_stride != Fact::Missing
                || dimension.byte_stride != Fact::Missing
                || self.catalog.children(dimension.id).next().is_some()
            {
                return Err(LayoutError::Unsupported);
            }
            ordinary(dimension)?;
            let lower = match dimension.lower_bound {
                Fact::Value(n) => wide_number(n),
                Fact::Missing if c_language => 0,
                _ => return Err(LayoutError::Unsupported),
            };
            let count =
                dimension_length(dimension, c_language).map_err(|_| LayoutError::InvalidLayout)?;
            if count == 0 {
                return Err(LayoutError::InvalidLayout);
            }
            elements = elements
                .checked_mul(count)
                .ok_or(LayoutError::InvalidLayout)?;
            dimensions += 1;
            self.emit(Token::Dimension { lower, count })?;
        }
        if dimensions == 0 {
            return Err(LayoutError::InvalidLayout);
        }
        let order = match node.ordering {
            Fact::Value(0) => 0,
            Fact::Value(1) => 1,
            Fact::Missing if dimensions == 1 || c_language => 0,
            _ => return Err(LayoutError::Unsupported),
        };
        self.emit(Token::Order(order))?;
        let element_bytes = self.visit(reference(node)?, depth + 1)?;
        if node.byte_stride != Fact::Missing
            && !matches!(node.byte_stride, Fact::Value(n) if n.nonnegative() == Some(element_bytes))
        {
            return Err(LayoutError::Unsupported);
        }
        let bytes = elements
            .checked_mul(element_bytes)
            .ok_or(LayoutError::InvalidLayout)?;
        if node.byte_size != Fact::Missing && fixed_size(node)? != bytes {
            return Err(LayoutError::InvalidLayout);
        }
        Ok(bytes)
    }
}
