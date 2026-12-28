//! Canonical, artifact-local target type and integer layout views.
//!
//! The existing DWARF catalog remains the only raw graph. These checked views
//! never derive target layout from the host ABI and confer no XCP access.

use crate::dwarf::{
    is_declaration, member_start, ArtifactContext, Catalog, CompilationContext, DieId, Fact, Kind,
    Node, Number, ResolveError,
};
use crate::selector::{Cursor, ResolutionError, Step, SymbolKey};
use crate::ByteOrder;
use std::collections::HashSet;

/// Failure to establish a complete, consistent target representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutError {
    Resolution(ResolveError),
    Selection(ResolutionError),
    MissingEvidence,
    Unsupported,
    Conflict,
    OutOfRange,
    WrongLength { expected: usize, actual: usize },
    AllocationFailed,
}

impl From<ResolveError> for LayoutError {
    fn from(error: ResolveError) -> Self {
        Self::Resolution(error)
    }
}

impl From<ResolutionError> for LayoutError {
    fn from(error: ResolutionError) -> Self {
        Self::Selection(error)
    }
}

/// Exact integer values, without a floating-point intermediate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IntegerValue {
    Signed(i64),
    Unsigned(u64),
}

/// Checked integer storage; fields are private to prevent invalid codecs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntegerLayout {
    bytes: u8,
    signed: bool,
    order: ByteOrder,
}

fn signed_bits(bits: u64, width: u8) -> i64 {
    let shift = 64 - u32::from(width);
    ((bits << shift) as i64) >> shift
}

impl IntegerLayout {
    /// Supports standard 8/16/32/64-bit integer encodings.
    pub fn new(bytes: u64, signed: bool, order: ByteOrder) -> Result<Self, LayoutError> {
        if !matches!(bytes, 1 | 2 | 4 | 8) {
            return Err(LayoutError::Unsupported);
        }
        Ok(Self {
            bytes: bytes as u8,
            signed,
            order,
        })
    }

    pub const fn bytes(self) -> usize {
        self.bytes as usize
    }

    pub const fn is_signed(self) -> bool {
        self.signed
    }

    pub const fn byte_order(self) -> ByteOrder {
        self.order
    }

    /// Decode exactly the specified number of bytes.
    pub fn decode(self, bytes: &[u8]) -> Result<IntegerValue, LayoutError> {
        let expected = self.bytes();
        if bytes.len() != expected {
            return Err(LayoutError::WrongLength {
                expected,
                actual: bytes.len(),
            });
        }
        let mut storage = [0; 8];
        let raw = match self.order {
            ByteOrder::LittleEndian => {
                storage[..expected].copy_from_slice(bytes);
                u64::from_le_bytes(storage)
            }
            ByteOrder::BigEndian => {
                storage[8 - expected..].copy_from_slice(bytes);
                u64::from_be_bytes(storage)
            }
        };
        Ok(self.value_from_bits(raw, self.bytes * 8))
    }

    fn value_from_bits(self, raw: u64, width: u8) -> IntegerValue {
        if self.signed {
            IntegerValue::Signed(signed_bits(raw, width))
        } else {
            IntegerValue::Unsigned(raw)
        }
    }

    fn checked_bits(self, value: IntegerValue) -> Result<u64, LayoutError> {
        let width = self.bytes * 8;
        match (self.signed, value) {
            (true, IntegerValue::Signed(value)) => {
                if width != 64 {
                    let limit = 1_i64 << (width - 1);
                    if !(-limit..limit).contains(&value) {
                        return Err(LayoutError::OutOfRange);
                    }
                }
                Ok(value as u64)
            }
            (false, IntegerValue::Unsigned(value)) => {
                if width != 64 && value >= 1_u64 << width {
                    return Err(LayoutError::OutOfRange);
                }
                Ok(value)
            }
            _ => Err(LayoutError::Conflict),
        }
    }

    /// Encode exact integer bytes for offline use. This is not a write grant.
    pub fn encode(self, value: IntegerValue) -> Result<EncodedInteger, LayoutError> {
        let raw = self.checked_bits(value)?;
        let mut bytes = [0; 8];
        let len = self.bytes();
        match self.order {
            ByteOrder::LittleEndian => bytes[..len].copy_from_slice(&raw.to_le_bytes()[..len]),
            ByteOrder::BigEndian => bytes[..len].copy_from_slice(&raw.to_be_bytes()[8 - len..]),
        }
        Ok(EncodedInteger { bytes, len })
    }

    fn constant(self, raw: Number, fixed_bits: Option<u8>) -> Result<IntegerValue, LayoutError> {
        let value = match (self.signed, raw) {
            (true, Number::Signed(value)) => IntegerValue::Signed(value),
            (true, Number::Unsigned(value)) => {
                let value = match fixed_bits {
                    Some(width @ (8 | 16 | 32 | 64)) => {
                        if width != 64 && value >= 1_u64 << width {
                            return Err(LayoutError::OutOfRange);
                        }
                        signed_bits(value, width)
                    }
                    Some(_) => return Err(LayoutError::Unsupported),
                    None => i64::try_from(value).map_err(|_| LayoutError::OutOfRange)?,
                };
                IntegerValue::Signed(value)
            }
            (false, Number::Unsigned(value)) => IntegerValue::Unsigned(value),
            (false, Number::Signed(value)) => {
                IntegerValue::Unsigned(u64::try_from(value).map_err(|_| LayoutError::OutOfRange)?)
            }
        };
        self.checked_bits(value)?;
        Ok(value)
    }
}

/// Owned exact wire representation, without allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedInteger {
    bytes: [u8; 8],
    len: usize,
}

impl EncodedInteger {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// One enumerator; aliases with equal discriminants remain distinct.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Enumerator<'a> {
    pub die: DieId,
    pub name: &'a [u8],
    pub value: IntegerValue,
}

/// Enum representation and exact labels from the defining artifact.
#[derive(Debug, Eq, PartialEq)]
pub struct EnumLayout<'a> {
    pub storage: IntegerLayout,
    pub variants: Vec<Enumerator<'a>>,
}

impl<'a> EnumLayout<'a> {
    /// Unknown discriminants retain their raw value and have no matching labels.
    pub fn labels(&self, value: IntegerValue) -> impl Iterator<Item = &'a [u8]> + '_ {
        self.variants
            .iter()
            .filter(move |variant| variant.value == value)
            .map(|variant| variant.name)
    }
}

/// Layout view of a type DIE; aggregate/array edges remain lazy in the catalog.
#[derive(Debug, Eq, PartialEq)]
pub enum TypeShape<'a> {
    Integer(IntegerLayout),
    Enumeration(EnumLayout<'a>),
    /// Float/boolean encodings are facts, not proof of a target-specific ABI.
    Base {
        encoding: u16,
    },
    Aggregate {
        kind: Kind,
    },
    Array {
        dimensions: Vec<u64>,
        element: DieId,
    },
    Pointer {
        pointee: Fact<DieId>,
    },
    Reference {
        referent: Fact<DieId>,
    },
}

/// Provenance and representation of an artifact-local type.
#[derive(Debug, Eq, PartialEq)]
pub struct TypeLayout<'a> {
    pub selected: DieId,
    pub definition: DieId,
    pub compilation_unit: CompilationContext<'a>,
    pub artifact: ArtifactContext,
    pub byte_size: u64,
    pub byte_order: ByteOrder,
    pub alignment: Option<u64>,
    pub read_only: bool,
    pub shape: TypeShape<'a>,
}

/// Exact storage range and bit mapping, relative to the containing aggregate.
/// Only reading bytes is supported. No read-modify-write operation is exposed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BitfieldLayout {
    offset: u64,
    bytes: u8,
    first_bit: u8,
    width: u8,
    integer: IntegerLayout,
    container: Option<StorageRange>,
}

/// Place of a bitfield in the integer loaded from its read unit, a run of
/// 1, 2, 4 or 8 bytes in the byte order of the target.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BitSlice {
    shift: u8,
    width: u8,
}

impl BitSlice {
    /// `None` unless 1 to 64 bits fit into a loaded 64-bit integer.
    #[must_use]
    pub const fn new(shift: u8, width: u8) -> Option<Self> {
        if width == 0 || shift as u16 + width as u16 > 64 {
            return None;
        }
        Some(Self { shift, width })
    }

    /// Bits of the loaded integer below the field.
    #[must_use]
    pub const fn shift(self) -> u8 {
        self.shift
    }

    #[must_use]
    pub const fn width(self) -> u8 {
        self.width
    }

    /// The field's bits, moved to bit 0; not sign-extended.
    #[must_use]
    pub const fn extract(self, loaded: u64) -> u64 {
        (loaded >> self.shift) & (u64::MAX >> (64 - self.width))
    }
}

/// Bytes to read for a bitfield, relative to the containing aggregate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ReadUnit {
    pub byte_offset: u64,
    pub byte_size: u64,
    pub bits: BitSlice,
}

/// Explicit storage extent, relative to the containing object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageRange {
    pub byte_offset: u64,
    pub byte_size: u64,
}

impl BitfieldLayout {
    /// The full DWARF storage container, when its extent is known.
    /// The minimum read range is exposed separately by byte_offset/byte_size.
    pub const fn container(self) -> Option<StorageRange> {
        self.container
    }

    pub const fn integer(self) -> IntegerLayout {
        self.integer
    }

    pub const fn byte_offset(self) -> u64 {
        self.offset
    }

    pub const fn byte_size(self) -> usize {
        self.bytes as usize
    }

    pub const fn bit_size(self) -> u8 {
        self.width
    }

    /// First value bit position in DWARF memory order within the read range.
    pub const fn first_bit(self) -> u8 {
        self.first_bit
    }

    /// Map each bit explicitly, including fields crossing byte boundaries.
    pub fn decode(self, bytes: &[u8]) -> Result<IntegerValue, LayoutError> {
        if bytes.len() != self.byte_size() {
            return Err(LayoutError::WrongLength {
                expected: self.byte_size(),
                actual: bytes.len(),
            });
        }
        let mut raw = 0_u64;
        for ordinal in 0..self.width {
            let bit = usize::from(self.first_bit) + usize::from(ordinal);
            let (storage_bit, value_bit) = match self.integer.order {
                ByteOrder::LittleEndian => (bit % 8, ordinal),
                ByteOrder::BigEndian => (7 - bit % 8, self.width - 1 - ordinal),
            };
            raw |= u64::from((bytes[bit / 8] >> storage_bit) & 1) << value_bit;
        }
        Ok(self.integer.value_from_bits(raw, self.width))
    }

    /// The smallest 1, 2, 4 or 8 bytes of the aggregate that hold the whole
    /// field, aligned to their size where the aggregate has room for it.
    fn read_unit(self, owner_bytes: u64) -> Option<ReadUnit> {
        let field = u64::from(self.bytes);
        let end = self.offset + field;
        let (byte_offset, byte_size) = [1_u64, 2, 4, 8]
            .into_iter()
            .filter(|&size| size >= field && size <= owner_bytes)
            .find_map(|size| {
                let aligned = self.offset / size * size;
                let fits = aligned + size >= end && aligned + size <= owner_bytes;
                fits.then_some((aligned, size))
            })
            .or_else(|| {
                // A packed field that crosses every aligned unit.
                let size = field.next_power_of_two();
                (size <= 8 && size <= owner_bytes)
                    .then(|| (self.offset.min(owner_bytes - size), size))
            })?;
        let first = (self.offset - byte_offset) * 8 + u64::from(self.first_bit);
        let shift = match self.integer.order {
            ByteOrder::LittleEndian => first,
            ByteOrder::BigEndian => byte_size * 8 - first - u64::from(self.width),
        };
        Some(ReadUnit {
            byte_offset,
            byte_size,
            bits: BitSlice::new(u8::try_from(shift).ok()?, self.width)?,
        })
    }

    fn from_memory_bits(
        start: u64,
        width: u64,
        owner_bytes: u64,
        integer: IntegerLayout,
    ) -> Result<Self, LayoutError> {
        if width == 0 || width > u64::from(integer.bytes) * 8 {
            return Err(LayoutError::OutOfRange);
        }
        let end = start.checked_add(width).ok_or(LayoutError::OutOfRange)?;
        if end.div_ceil(8) > owner_bytes {
            return Err(LayoutError::OutOfRange);
        }
        let offset = start / 8;
        let bytes = end.div_ceil(8) - offset;
        Ok(Self {
            offset,
            bytes: u8::try_from(bytes).map_err(|_| LayoutError::OutOfRange)?,
            first_bit: (start % 8) as u8,
            width: width as u8,
            integer,
            container: None,
        })
    }

    fn legacy_start(
        offset: u64,
        container_bytes: u64,
        high_offset: i64,
        width: u64,
        order: ByteOrder,
    ) -> Result<u64, LayoutError> {
        let container_bits = i128::from(container_bytes) * 8;
        let high_offset = i128::from(high_offset);
        let below = container_bits - high_offset - i128::from(width);
        if below < 0 {
            return Err(LayoutError::OutOfRange);
        }
        let within = match order {
            ByteOrder::LittleEndian => below,
            ByteOrder::BigEndian => high_offset,
        };
        u64::try_from(i128::from(offset) * 8 + within).map_err(|_| LayoutError::OutOfRange)
    }
}

/// A checked member view; bitfields deliberately do not use scalar addressing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemberStorage {
    Bytes(crate::dwarf::MemberLayout),
    Bits {
        member: DieId,
        type_id: DieId,
        layout: BitfieldLayout,
    },
}

/// A normalized static ELF symbol candidate. Never an ECU address or access grant.
#[derive(Debug, Eq, PartialEq)]
pub struct ResolvedSymbol<'a> {
    pub root: DieId,
    pub member: Option<DieId>,
    pub address_candidate: u64,
    pub byte_size: u64,
    pub ty: TypeLayout<'a>,
    pub bitfield: Option<BitfieldLayout>,
    pub const_qualified: bool,
}

/// Canonical view over the single existing raw graph. No duplicate parser,
/// persistent addresses, host ABI inference or access authority.
pub struct TypeGraph<'catalog, 'elf> {
    catalog: &'catalog Catalog<'elf>,
}

/// DW_ATE_boolean.
const BOOLEAN: u16 = 0x02;

fn number(fact: Fact<Number>) -> Result<u64, LayoutError> {
    match fact {
        Fact::Value(value) => value.nonnegative().ok_or(LayoutError::OutOfRange),
        Fact::Missing => Err(LayoutError::MissingEvidence),
        Fact::Unsupported => Err(LayoutError::Unsupported),
    }
}

fn optional_number(fact: Fact<Number>) -> Result<Option<u64>, LayoutError> {
    match fact {
        Fact::Missing => Ok(None),
        other => number(other).map(Some),
    }
}

fn signed_encoding(encoding: u16) -> Result<bool, LayoutError> {
    match encoding {
        0x05 | 0x06 => Ok(true),
        0x07 | 0x08 => Ok(false),
        _ => Err(LayoutError::Unsupported),
    }
}

fn encoding(fact: Fact<u16>) -> Result<u16, LayoutError> {
    match fact {
        Fact::Value(value) => Ok(value),
        Fact::Missing => Err(LayoutError::MissingEvidence),
        Fact::Unsupported => Err(LayoutError::Unsupported),
    }
}

fn reference(fact: Fact<DieId>) -> Result<DieId, LayoutError> {
    match fact {
        Fact::Value(id) => Ok(id),
        Fact::Missing => Err(LayoutError::MissingEvidence),
        Fact::Unsupported => Err(LayoutError::Unsupported),
    }
}

fn validate_node(node: &Node<'_>) -> Result<(), LayoutError> {
    if is_declaration(node)
        || node.address_class != Fact::Missing
        || node.endianity != Fact::Missing
        || node.bit_stride != Fact::Missing
    {
        return Err(LayoutError::Unsupported);
    }
    Ok(())
}

impl<'catalog, 'elf> TypeGraph<'catalog, 'elf> {
    pub const fn new(catalog: &'catalog Catalog<'elf>) -> Self {
        Self { catalog }
    }

    fn definition(&self, mut id: DieId) -> Result<(&'catalog Node<'elf>, bool), LayoutError> {
        let mut read_only = false;
        for _ in 0..64 {
            let node = self.catalog.get(id).ok_or(ResolveError::Missing)?;
            validate_node(node)?;
            match node.kind {
                Kind::Const | Kind::Typedef | Kind::Volatile | Kind::Restrict => {
                    read_only |= node.kind == Kind::Const;
                    let next = reference(node.type_ref)?;
                    if let Some(size) = optional_number(node.byte_size)? {
                        if size != self.catalog.type_byte_size(next)? {
                            return Err(LayoutError::Conflict);
                        }
                    }
                    id = next;
                }
                _ => return Ok((node, read_only)),
            }
        }
        Err(ResolveError::ReferenceCycleOrLimit.into())
    }

    fn unit(&self, node: &Node<'_>) -> Result<DieId, LayoutError> {
        let mut id = node.id;
        for _ in 0..=128 {
            let current = self.catalog.get(id).ok_or(ResolveError::Missing)?;
            if let Some(parent) = current.parent {
                id = parent;
            } else {
                return Ok(id);
            }
        }
        Err(ResolveError::ReferenceCycleOrLimit.into())
    }

    fn integer_base(&self, node: &Node<'_>) -> Result<IntegerLayout, LayoutError> {
        if node.kind != Kind::BaseType
            || node.bit_size != Fact::Missing
            || node.data_bit_offset != Fact::Missing
            || node.legacy_bit_offset != Fact::Missing
        {
            return Err(LayoutError::Unsupported);
        }
        IntegerLayout::new(
            self.catalog.type_byte_size(node.id)?,
            signed_encoding(encoding(node.encoding)?)?,
            self.catalog.byte_order(),
        )
    }

    fn enum_storage(&self, node: &Node<'_>) -> Result<IntegerLayout, LayoutError> {
        if node.bit_size != Fact::Missing
            || node.data_bit_offset != Fact::Missing
            || node.legacy_bit_offset != Fact::Missing
        {
            return Err(LayoutError::Unsupported);
        }
        let explicit = match node.encoding {
            Fact::Missing => None,
            other => Some(signed_encoding(encoding(other)?)?),
        };
        let underlying = match node.type_ref {
            Fact::Missing => None,
            other => Some(self.integer_base(self.definition(reference(other)?)?.0)?),
        };
        let bytes = match optional_number(node.byte_size)? {
            Some(bytes) => bytes,
            None => underlying
                .map(|layout| u64::from(layout.bytes))
                .ok_or(LayoutError::MissingEvidence)?,
        };
        let signed = explicit
            .or(underlying.map(IntegerLayout::is_signed))
            .ok_or(LayoutError::MissingEvidence)?;
        let layout = IntegerLayout::new(bytes, signed, self.catalog.byte_order())?;
        if underlying.is_some_and(|base| base != layout) {
            return Err(LayoutError::Conflict);
        }
        Ok(layout)
    }

    /// Enum layout for reading values, also from compilers that omit the
    /// underlying type (DWARF 2/3).
    ///
    /// Signedness is not guessed: without evidence the storage is the raw
    /// unsigned value. Enumerators whose raw value would then depend on the
    /// signedness are left out, so that no value gets a wrong name, and an
    /// enum with a negative enumerator stays unavailable.
    pub fn readable_enum(&self, id: DieId) -> Result<EnumLayout<'elf>, LayoutError> {
        match self.layout(id) {
            Ok(TypeLayout {
                shape: TypeShape::Enumeration(layout),
                ..
            }) => return Ok(layout),
            Ok(_) => return Err(LayoutError::Unsupported),
            Err(LayoutError::MissingEvidence) => {}
            Err(error) => return Err(error),
        }
        let (node, _) = self.definition(id)?;
        if node.kind != Kind::Enumeration
            || node.encoding != Fact::Missing
            || node.type_ref != Fact::Missing
        {
            return Err(LayoutError::MissingEvidence);
        }
        let storage =
            IntegerLayout::new(number(node.byte_size)?, false, self.catalog.byte_order())?;
        let mut variants = Vec::new();
        for child in self.catalog.children(node.id) {
            if child.kind != Kind::Enumerator {
                continue;
            }
            let name = child.name.ok_or(LayoutError::MissingEvidence)?;
            let raw = number(child.constant)?;
            let ambiguous = child
                .constant_bits
                .is_some_and(|bits| raw >> (bits - 1) != 0);
            let value = IntegerValue::Unsigned(raw);
            storage.checked_bits(value)?;
            if ambiguous {
                continue;
            }
            variants
                .try_reserve(1)
                .map_err(|_| LayoutError::AllocationFailed)?;
            variants.push(Enumerator {
                die: child.id,
                name,
                value,
            });
        }
        Ok(EnumLayout { storage, variants })
    }

    /// Resolve a type's definition without expanding arrays or following pointers.
    pub fn layout(&self, id: DieId) -> Result<TypeLayout<'elf>, LayoutError> {
        let (node, read_only) = self.definition(id)?;
        let alignment = optional_number(node.alignment)?;
        if alignment.is_some_and(|value| !value.is_power_of_two()) {
            return Err(LayoutError::OutOfRange);
        }
        let shape = match node.kind {
            Kind::BaseType => match encoding(node.encoding)? {
                0x05..=0x08 => TypeShape::Integer(self.integer_base(node)?),
                value @ (0x02 | 0x04)
                    if node.bit_size == Fact::Missing
                        && node.data_bit_offset == Fact::Missing
                        && node.legacy_bit_offset == Fact::Missing =>
                {
                    TypeShape::Base { encoding: value }
                }
                _ => return Err(LayoutError::Unsupported),
            },
            Kind::Enumeration => {
                let storage = self.enum_storage(node)?;
                let mut variants = Vec::new();
                for child in self.catalog.children(node.id) {
                    if child.kind != Kind::Enumerator {
                        continue;
                    }
                    let name = child.name.ok_or(LayoutError::MissingEvidence)?;
                    let raw = match child.constant {
                        Fact::Value(raw) => raw,
                        Fact::Missing => return Err(LayoutError::MissingEvidence),
                        Fact::Unsupported => return Err(LayoutError::Unsupported),
                    };
                    let value = storage.constant(raw, child.constant_bits)?;
                    variants
                        .try_reserve(1)
                        .map_err(|_| LayoutError::AllocationFailed)?;
                    variants.push(Enumerator {
                        die: child.id,
                        name,
                        value,
                    });
                }
                TypeShape::Enumeration(EnumLayout { storage, variants })
            }
            Kind::Structure | Kind::Class | Kind::Union => TypeShape::Aggregate { kind: node.kind },
            Kind::Array => TypeShape::Array {
                dimensions: self.catalog.array_extents(node.id)?,
                element: reference(node.type_ref)?,
            },
            Kind::Pointer => TypeShape::Pointer {
                pointee: node.type_ref,
            },
            Kind::Reference => TypeShape::Reference {
                referent: node.type_ref,
            },
            _ => return Err(LayoutError::Unsupported),
        };
        let byte_size = match &shape {
            TypeShape::Enumeration(layout) => u64::from(layout.storage.bytes),
            _ => self.catalog.type_byte_size(node.id)?,
        };
        Ok(TypeLayout {
            selected: id,
            definition: node.id,
            compilation_unit: *self
                .catalog
                .compilation_context(self.unit(node)?)
                .ok_or(LayoutError::MissingEvidence)?,
            artifact: self.catalog.artifact_context(),
            byte_size,
            byte_order: self.catalog.byte_order(),
            alignment,
            read_only,
            shape,
        })
    }

    /// Validate a single member without treating bitfields as byte scalars.
    pub fn member(&self, owner: DieId, name: &[u8]) -> Result<MemberStorage, LayoutError> {
        let (owner, _) = self.definition(owner)?;
        if !matches!(owner.kind, Kind::Structure | Kind::Class | Kind::Union) {
            return Err(LayoutError::Unsupported);
        }
        let mut matches = self
            .catalog
            .children(owner.id)
            .filter(|node| node.kind == Kind::Member && node.name == Some(name));
        let member = matches.next().ok_or(ResolveError::Missing)?;
        if matches.next().is_some() {
            return Err(ResolveError::Ambiguous.into());
        }
        self.member_by_id(owner.id, member.id)
    }

    /// Validate a direct member by its DIE, including unnamed members.
    pub fn member_by_id(&self, owner: DieId, member: DieId) -> Result<MemberStorage, LayoutError> {
        self.member_storage(owner, member, |base| match base.kind {
            Kind::Enumeration => self.enum_storage(base),
            Kind::BaseType => self.integer_base(base),
            _ => Err(LayoutError::Unsupported),
        })
    }

    /// Where to read a bitfield. Like [`Self::readable_enum`], this accepts an
    /// enum without evidence of its signedness as raw unsigned value, and a
    /// boolean of one bit. `None` for every other member.
    pub(crate) fn readable_bits(&self, owner: DieId, name: &[u8]) -> Option<(DieId, ReadUnit)> {
        let (owner, _) = self.definition(owner).ok()?;
        let mut matches = self
            .catalog
            .children(owner.id)
            .filter(|node| node.kind == Kind::Member && node.name == Some(name));
        let member = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let storage = self.member_storage(owner.id, member.id, |base| match base.kind {
            Kind::Enumeration => Ok(self.readable_enum(base.id)?.storage),
            Kind::BaseType
                if base.encoding == Fact::Value(BOOLEAN)
                    && number(member.bit_size)? == 1
                    && number(base.byte_size)? == 1 =>
            {
                IntegerLayout::new(1, false, self.catalog.byte_order())
            }
            Kind::BaseType => self.integer_base(base),
            _ => Err(LayoutError::Unsupported),
        });
        let Ok(MemberStorage::Bits {
            type_id, layout, ..
        }) = storage
        else {
            return None;
        };
        let owner_bytes = self.catalog.type_byte_size(owner.id).ok()?;
        Some((type_id, layout.read_unit(owner_bytes)?))
    }

    fn member_storage(
        &self,
        owner: DieId,
        member: DieId,
        integer: impl Fn(&Node<'_>) -> Result<IntegerLayout, LayoutError>,
    ) -> Result<MemberStorage, LayoutError> {
        let (owner, _) = self.definition(owner)?;
        let member = self.catalog.get(member).ok_or(ResolveError::Missing)?;
        if !matches!(owner.kind, Kind::Structure | Kind::Class | Kind::Union)
            || member.parent != Some(owner.id)
            || member.kind != Kind::Member
        {
            return Err(LayoutError::Unsupported);
        }
        validate_node(member)?;
        if member.bit_size == Fact::Missing
            && member.data_bit_offset == Fact::Missing
            && member.legacy_bit_offset == Fact::Missing
        {
            let layout = self.catalog.member_layout_by_id(owner.id, member.id)?;
            if let Some(alignment) = optional_number(member.alignment)? {
                if !alignment.is_power_of_two() || !layout.byte_offset.is_multiple_of(alignment) {
                    return Err(LayoutError::Conflict);
                }
            }
            return Ok(MemberStorage::Bytes(layout));
        }
        let type_id = reference(member.type_ref)?;
        let (base, _) = self.definition(type_id)?;
        let integer = integer(base)?;
        let width = number(member.bit_size)?;
        let owner_bytes = self.catalog.type_byte_size(owner.id)?;
        let explicit_bytes = optional_number(member.byte_size)?;
        let offset = optional_number(member_start(owner, member))?;
        let mut container = None;
        let start = match (member.data_bit_offset, member.legacy_bit_offset) {
            (Fact::Value(data), Fact::Missing) if member.dwarf_version >= 4 => {
                let start = number(Fact::Value(data))?;
                if let Some(offset) = offset {
                    if start / 8 < offset {
                        return Err(LayoutError::Conflict);
                    }
                    if let Some(bytes) = explicit_bytes {
                        let end = offset.checked_add(bytes).ok_or(LayoutError::OutOfRange)?;
                        if bytes == 0
                            || end > owner_bytes
                            || start
                                .checked_add(width)
                                .is_none_or(|bit_end| bit_end.div_ceil(8) > end)
                        {
                            return Err(LayoutError::Conflict);
                        }
                        container = Some(StorageRange {
                            byte_offset: offset,
                            byte_size: bytes,
                        });
                    }
                } else if explicit_bytes.is_some() {
                    // Without a container origin its declared extent cannot be checked.
                    return Err(LayoutError::MissingEvidence);
                }
                start
            }
            (Fact::Missing, Fact::Value(high)) => {
                let offset = offset.ok_or(LayoutError::MissingEvidence)?;
                let bytes = explicit_bytes.unwrap_or(u64::from(integer.bytes));
                let end = offset.checked_add(bytes).ok_or(LayoutError::OutOfRange)?;
                // In a packed record GCC and Clang describe a container that
                // is longer than the record, or a field that ends behind its
                // container (a negative offset). That is only proven for
                // little endian; the field itself stays inside the record.
                let little = integer.order == ByteOrder::LittleEndian;
                let high = match high {
                    Number::Signed(high) => high,
                    #[allow(clippy::cast_possible_wrap)] // -1 written as a 64-bit constant
                    Number::Unsigned(high) => high as i64,
                };
                if bytes == 0 || !little && (end > owner_bytes || high < 0) {
                    return Err(LayoutError::OutOfRange);
                }
                if end <= owner_bytes && high >= 0 {
                    container = Some(StorageRange {
                        byte_offset: offset,
                        byte_size: bytes,
                    });
                }
                BitfieldLayout::legacy_start(offset, bytes, high, width, integer.order)?
            }
            (Fact::Missing, Fact::Missing) => return Err(LayoutError::MissingEvidence),
            _ => return Err(LayoutError::Unsupported),
        };
        let mut layout = BitfieldLayout::from_memory_bits(start, width, owner_bytes, integer)?;
        layout.container = container;
        Ok(MemberStorage::Bits {
            member: member.id,
            type_id,
            layout,
        })
    }

    /// Resolve the existing logical selector through static members and array
    /// elements. Only a terminal bitfield can have non-byte storage.
    /// No implicit pointer traversal or live ECU binding is introduced.
    pub fn resolve_symbol(&self, key: &SymbolKey) -> Result<ResolvedSymbol<'elf>, LayoutError> {
        let mut cursor = Cursor::for_selector(self.catalog, key)?;
        let mut selected_member = None;
        for (index, step) in key.steps.iter().enumerate() {
            if let (true, Step::Member { name }) = (index + 1 == key.steps.len(), step) {
                let parent = cursor.resolved(self.catalog)?;
                let member_storage = self.member(parent.selected_type(), name.as_bytes())?;
                if let MemberStorage::Bytes(member) = member_storage {
                    selected_member = Some(member.member);
                }
                if let MemberStorage::Bits {
                    member,
                    type_id,
                    layout,
                } = member_storage
                {
                    let bytes = layout.byte_size() as u64;
                    if layout
                        .byte_offset()
                        .checked_add(bytes)
                        .is_none_or(|end| end > parent.byte_size())
                    {
                        return Err(LayoutError::OutOfRange);
                    }
                    let ty = self.layout(type_id)?;
                    return Ok(ResolvedSymbol {
                        root: parent.root().id,
                        member: Some(member),
                        address_candidate: parent
                            .address_candidate()
                            .checked_add(layout.byte_offset())
                            .ok_or(LayoutError::OutOfRange)?,
                        byte_size: bytes,
                        const_qualified: parent.read_only() || ty.read_only,
                        ty,
                        bitfield: Some(layout),
                    });
                }
            }
            cursor = cursor.step(self.catalog, step)?;
        }
        let resolved = cursor.resolved(self.catalog)?;
        let ty = self.layout(resolved.selected_type())?;
        if ty.byte_size != resolved.byte_size() {
            return Err(LayoutError::Conflict);
        }
        Ok(ResolvedSymbol {
            root: resolved.root().id,
            member: selected_member,
            address_candidate: resolved.address_candidate(),
            byte_size: resolved.byte_size(),
            const_qualified: resolved.read_only() || ty.read_only,
            ty,
            bitfield: None,
        })
    }

    /// Validate all reachable by-value type edges without materializing arrays.
    /// Pointer/reference targets are never dereferenced or recursively expanded.
    /// Reject unproved layouts and overlapping non-union value ranges.
    pub fn validate(&self, id: DieId) -> Result<(), LayoutError> {
        self.validate_at(id, &mut Vec::new(), &mut HashSet::new())
    }

    fn validate_at(
        &self,
        id: DieId,
        active: &mut Vec<DieId>,
        complete: &mut HashSet<usize>,
    ) -> Result<(), LayoutError> {
        if complete.contains(&id.0) {
            return Ok(());
        }
        if active.len() >= 64 || active.contains(&id) {
            return Err(ResolveError::ReferenceCycleOrLimit.into());
        }
        active
            .try_reserve(1)
            .map_err(|_| LayoutError::AllocationFailed)?;
        active.push(id);
        let layout = self.layout(id)?;
        match layout.shape {
            TypeShape::Aggregate { kind } => {
                let mut ranges = Vec::new();
                for child in self.catalog.children(layout.definition) {
                    if child.kind != Kind::Member {
                        // Inheritance and discriminated variants need their own
                        // explicit structural semantics; never silently omit them.
                        if matches!(child.kind, Kind::Other(0x1c | 0x19 | 0x33)) {
                            return Err(LayoutError::Unsupported);
                        }
                        continue;
                    }
                    let (type_id, start, width) =
                        match self.member_by_id(layout.definition, child.id)? {
                            MemberStorage::Bytes(member) => (
                                member.type_id,
                                member
                                    .byte_offset
                                    .checked_mul(8)
                                    .ok_or(LayoutError::OutOfRange)?,
                                member
                                    .byte_size
                                    .checked_mul(8)
                                    .ok_or(LayoutError::OutOfRange)?,
                            ),
                            MemberStorage::Bits {
                                type_id, layout, ..
                            } => (
                                type_id,
                                layout
                                    .byte_offset()
                                    .checked_mul(8)
                                    .and_then(|offset| {
                                        offset.checked_add(u64::from(layout.first_bit()))
                                    })
                                    .ok_or(LayoutError::OutOfRange)?,
                                u64::from(layout.bit_size()),
                            ),
                        };
                    let end = start.checked_add(width).ok_or(LayoutError::OutOfRange)?;
                    if kind != Kind::Union {
                        ranges
                            .try_reserve(1)
                            .map_err(|_| LayoutError::AllocationFailed)?;
                        ranges.push((start, end));
                    }
                    self.validate_at(type_id, active, complete)?;
                }
                ranges.sort_unstable();
                if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
                    return Err(LayoutError::Conflict);
                }
            }
            TypeShape::Array { element, .. } => self.validate_at(element, active, complete)?,
            TypeShape::Pointer { pointee } => {
                if let Fact::Value(id) = pointee {
                    self.catalog.get(id).ok_or(ResolveError::Missing)?;
                } else if pointee == Fact::Unsupported {
                    return Err(LayoutError::Unsupported);
                }
            }
            TypeShape::Reference { referent } => {
                self.catalog
                    .get(reference(referent)?)
                    .ok_or(ResolveError::Missing)?;
            }
            _ => {}
        }
        active.pop();
        complete
            .try_reserve(1)
            .map_err(|_| LayoutError::AllocationFailed)?;
        complete.insert(id.0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_read_unit_of_a_bitfield_holds_the_same_bits() {
        let memory: [u8; 11] = [
            0xa7, 0x31, 0xfe, 0x0c, 0x95, 0x5b, 0xe2, 0x48, 0xd6, 0x13, 0x7a,
        ];
        let mut refused = 0;
        for order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
            for owner in [1_u64, 2, 3, 4, 8, 11] {
                for width in 1..=64_u64 {
                    for start in 0..(owner * 8).saturating_sub(width - 1) {
                        let integer = IntegerLayout::new(8, false, order).unwrap();
                        let field =
                            BitfieldLayout::from_memory_bits(start, width, owner, integer).unwrap();
                        let Some(unit) = field.read_unit(owner) else {
                            // Nine bytes, or no unit inside a small packed record.
                            refused += 1;
                            assert!(field.bytes == 9 || owner < 4 || owner == 11);
                            continue;
                        };
                        assert!(unit.byte_offset + unit.byte_size <= owner);
                        let size = unit.byte_size as usize;
                        let from = unit.byte_offset as usize;
                        let mut loaded = [0; 8];
                        let loaded = match order {
                            ByteOrder::LittleEndian => {
                                loaded[..size].copy_from_slice(&memory[from..from + size]);
                                u64::from_le_bytes(loaded)
                            }
                            ByteOrder::BigEndian => {
                                loaded[8 - size..].copy_from_slice(&memory[from..from + size]);
                                u64::from_be_bytes(loaded)
                            }
                        };
                        let offset = field.offset as usize;
                        let direct = field
                            .decode(&memory[offset..offset + field.byte_size()])
                            .unwrap();
                        assert_eq!(
                            IntegerValue::Unsigned(unit.bits.extract(loaded)),
                            direct,
                            "{order:?} {owner} {start}+{width}"
                        );
                    }
                }
            }
        }
        assert!(refused > 0);
        assert_eq!(BitSlice::new(60, 5), None);
        assert_eq!(BitSlice::new(0, 0), None);
        assert_eq!(BitSlice::new(0, 64).unwrap().extract(u64::MAX), u64::MAX);
    }

    #[test]
    fn exact_integer_extremes_and_endian_roundtrips() {
        for order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
            for bytes in [1, 2, 4, 8] {
                let signed = IntegerLayout::new(bytes, true, order).unwrap();
                let unsigned = IntegerLayout::new(bytes, false, order).unwrap();
                let width = bytes * 8;
                let min = if width == 64 {
                    i64::MIN
                } else {
                    -(1_i64 << (width - 1))
                };
                let max = if width == 64 {
                    u64::MAX
                } else {
                    (1_u64 << width) - 1
                };
                let encoded = signed.encode(IntegerValue::Signed(min)).unwrap();
                assert_eq!(
                    signed.decode(encoded.as_bytes()),
                    Ok(IntegerValue::Signed(min))
                );
                let encoded = unsigned.encode(IntegerValue::Unsigned(max)).unwrap();
                assert_eq!(
                    unsigned.decode(encoded.as_bytes()),
                    Ok(IntegerValue::Unsigned(max))
                );
                assert!(signed.decode(&[]).is_err());
                if width < 64 {
                    assert_eq!(
                        unsigned.encode(IntegerValue::Unsigned(max + 1)),
                        Err(LayoutError::OutOfRange)
                    );
                }
            }
        }
        let little = IntegerLayout::new(2, false, ByteOrder::LittleEndian).unwrap();
        let big = IntegerLayout::new(2, false, ByteOrder::BigEndian).unwrap();
        assert_eq!(
            little.decode(&[0x34, 0x12]),
            Ok(IntegerValue::Unsigned(0x1234))
        );
        assert_eq!(
            big.decode(&[0x12, 0x34]),
            Ok(IntegerValue::Unsigned(0x1234))
        );
        assert_eq!(
            IntegerLayout::new(3, false, ByteOrder::LittleEndian),
            Err(LayoutError::Unsupported)
        );
    }

    #[test]
    fn constants_keep_forms_and_exact_ranges() {
        let layout = IntegerLayout::new(2, true, ByteOrder::LittleEndian).unwrap();
        assert_eq!(
            layout.constant(Number::Unsigned(0xfe), Some(8)),
            Ok(IntegerValue::Signed(-2))
        );
        assert_eq!(
            layout.constant(Number::Unsigned(0xfe), None),
            Ok(IntegerValue::Signed(254))
        );
        assert_eq!(
            layout.constant(Number::Unsigned(0x10000), None),
            Err(LayoutError::OutOfRange)
        );
        let unsigned = IntegerLayout::new(8, false, ByteOrder::BigEndian).unwrap();
        assert_eq!(
            unsigned.constant(Number::Unsigned(u64::MAX), Some(64)),
            Ok(IntegerValue::Unsigned(u64::MAX))
        );
        assert_eq!(
            unsigned.constant(Number::Signed(-1), None),
            Err(LayoutError::OutOfRange)
        );
    }

    #[test]
    fn modern_bitfields_cross_bytes_in_both_orders() {
        let little = IntegerLayout::new(2, false, ByteOrder::LittleEndian).unwrap();
        let big = IntegerLayout::new(2, false, ByteOrder::BigEndian).unwrap();
        let le = BitfieldLayout::from_memory_bits(6, 5, 2, little).unwrap();
        let be = BitfieldLayout::from_memory_bits(6, 5, 2, big).unwrap();
        assert_eq!(le.decode(&[0x40, 0x05]), Ok(IntegerValue::Unsigned(21)));
        assert_eq!(be.decode(&[0x02, 0xa0]), Ok(IntegerValue::Unsigned(21)));
        let signed = IntegerLayout::new(2, true, ByteOrder::LittleEndian).unwrap();
        let field = BitfieldLayout::from_memory_bits(6, 5, 2, signed).unwrap();
        assert_eq!(field.decode(&[0x80, 0x07]), Ok(IntegerValue::Signed(-2)));
        assert!(field.decode(&[0xff]).is_err());
        assert!(BitfieldLayout::from_memory_bits(7, 2, 1, little).is_err());
        assert!(BitfieldLayout::from_memory_bits(u64::MAX, 1, u64::MAX, little).is_err());
        assert!(BitfieldLayout::from_memory_bits(0, 0, 2, little).is_err());
    }

    #[test]
    fn legacy_high_offset_is_not_modern_memory_offset() {
        let le = ByteOrder::LittleEndian;
        let be = ByteOrder::BigEndian;
        assert_eq!(BitfieldLayout::legacy_start(2, 2, 3, 5, le), Ok(24));
        assert_eq!(BitfieldLayout::legacy_start(2, 2, 3, 5, be), Ok(19));
        assert!(BitfieldLayout::legacy_start(0, 1, 7, 2, le).is_err());
        let signed = IntegerLayout::new(8, true, le).unwrap();
        let field = BitfieldLayout::from_memory_bits(1, 64, 9, signed).unwrap();
        assert_eq!(
            field.decode(&[0, 0, 0, 0, 0, 0, 0, 0, 1]),
            Ok(IntegerValue::Signed(i64::MIN))
        );
    }
}
