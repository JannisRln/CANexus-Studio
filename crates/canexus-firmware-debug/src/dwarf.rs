//! DWARF DIE catalog, with target layout facts and explicit unknowns.
//!
//! The catalog never evaluates arbitrary location expressions or reads ECU
//! memory. DIE identities are artifact-local, not persistent symbol keys.

use crate::elf::{parse_elf, Class, ElfHeader, ElfIdentityError};
use crate::symbols::{section, CatalogError};
use crate::ByteOrder;
use gimli::{self, AttributeValue, Dwarf, EndianSlice, RunTimeEndian, UnitType};

type Slice<'a> = EndianSlice<'a, RunTimeEndian>;
type Entry<'a, 'b, 'c> = gimli::DebuggingInformationEntry<'a, 'b, Slice<'c>>;
type DebugSections<'a> = Vec<(&'a [u8], &'a [u8])>;

/// Optional caller-imposed work ceilings. The default admits complete local
/// firmware artifacts without fixed size or symbol-count ceilings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub max_debug_bytes: usize,
    pub max_units: usize,
    pub max_entries: usize,
    pub max_depth: usize,
    pub max_name_bytes: usize,
    pub max_total_name_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_debug_bytes: usize::MAX,
            max_units: usize::MAX,
            max_entries: usize::MAX,
            max_depth: usize::MAX,
            max_name_bytes: usize::MAX,
            max_total_name_bytes: usize::MAX,
        }
    }
}

/// Parsing never returns a partially constructed catalog on failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Elf(ElfIdentityError),
    Section(CatalogError),
    Dwarf(gimli::Error),
    InvalidSectionNames,
    DuplicateDebugSection,
    CompressedDebugSection,
    UnsupportedUnit,
    RelocatableElf,
    UnterminatedStringPool,
    InvalidTree,
    LimitExceeded,
    AllocationFailed,
}

impl From<ElfIdentityError> for Error {
    fn from(value: ElfIdentityError) -> Self {
        Self::Elf(value)
    }
}

impl From<CatalogError> for Error {
    fn from(value: CatalogError) -> Self {
        Self::Section(value)
    }
}

impl From<gimli::Error> for Error {
    fn from(value: gimli::Error) -> Self {
        Self::Dwarf(value)
    }
}

/// Distinguishes absent facts from present but unsupported representations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fact<T> {
    Missing,
    Unsupported,
    Value(T),
}

/// Offset in the artifact's .debug_info section.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DieId(pub usize);

/// Preserves signed bounds and unsigned target sizes without host casts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Number {
    Signed(i64),
    Unsigned(u64),
}

impl Number {
    /// Converts only nonnegative values.
    #[must_use]
    pub fn nonnegative(self) -> Option<u64> {
        match self {
            Self::Signed(value) => u64::try_from(value).ok(),
            Self::Unsigned(value) => Some(value),
        }
    }
}

/// Supported DIE categories; other tags remain discoverable as raw numbers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    CompilationUnit,
    Variable,
    BaseType,
    Structure,
    Class,
    Union,
    Array,
    Subrange,
    Enumeration,
    Enumerator,
    Pointer,
    Reference,
    Typedef,
    Const,
    Volatile,
    Restrict,
    Member,
    Other(u16),
}

impl Kind {
    /// Type of a function, as a pointer to it refers to.
    pub const SUBROUTINE: Self = Self::Other(gimli::DW_TAG_subroutine_type.0);
}

fn kind(tag: gimli::DwTag) -> Kind {
    match tag {
        gimli::DW_TAG_compile_unit => Kind::CompilationUnit,
        gimli::DW_TAG_variable => Kind::Variable,
        gimli::DW_TAG_base_type => Kind::BaseType,
        gimli::DW_TAG_structure_type => Kind::Structure,
        gimli::DW_TAG_class_type => Kind::Class,
        gimli::DW_TAG_union_type => Kind::Union,
        gimli::DW_TAG_array_type => Kind::Array,
        gimli::DW_TAG_subrange_type => Kind::Subrange,
        gimli::DW_TAG_enumeration_type => Kind::Enumeration,
        gimli::DW_TAG_enumerator => Kind::Enumerator,
        gimli::DW_TAG_pointer_type => Kind::Pointer,
        gimli::DW_TAG_reference_type | gimli::DW_TAG_rvalue_reference_type => Kind::Reference,
        gimli::DW_TAG_typedef => Kind::Typedef,
        gimli::DW_TAG_const_type => Kind::Const,
        gimli::DW_TAG_volatile_type => Kind::Volatile,
        gimli::DW_TAG_restrict_type => Kind::Restrict,
        gimli::DW_TAG_member => Kind::Member,
        other => Kind::Other(other.0),
    }
}

/// A location candidate is not an XCP address or permission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Location {
    Missing,
    StaticCandidate(u64),
    RelocationRequired(u64),
    DynamicOrUnsupported,
}

/// Raw target layout facts. A missing attribute is not a guessed value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Node<'a> {
    pub id: DieId,
    pub parent: Option<DieId>,
    pub kind: Kind,
    pub name: Option<&'a [u8]>,
    pub type_ref: Fact<DieId>,
    pub byte_size: Fact<Number>,
    pub member_offset: Fact<Number>,
    pub bit_size: Fact<Number>,
    pub data_bit_offset: Fact<Number>,
    pub legacy_bit_offset: Fact<Number>,
    pub lower_bound: Fact<Number>,
    pub upper_bound: Fact<Number>,
    pub count: Fact<Number>,
    pub byte_stride: Fact<Number>,
    pub bit_stride: Fact<Number>,
    pub constant: Fact<Number>,
    /// Fixed-width constant form, when present; distinct from ULEB128/SLEB128.
    pub constant_bits: Option<u8>,
    pub encoding: Fact<u16>,
    pub endianity: Fact<u16>,
    pub declaration: Fact<bool>,
    pub address_class: Fact<Number>,
    pub ordering: Fact<u16>,
    pub language: Fact<u16>,
    pub address_size: u8,
    pub dwarf_version: u16,
    pub alignment: Fact<Number>,
    pub location: Location,
    subtree_end: usize,
}

/// Failure to obtain a unique, supported static layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolveError {
    Missing,
    Ambiguous,
    Unsupported,
    ReferenceCycleOrLimit,
    InvalidBounds,
}

/// A byte-addressable member relative to its containing object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemberLayout {
    pub member: DieId,
    pub type_id: DieId,
    pub byte_offset: u64,
    pub byte_size: u64,
}

/// Byte range of an array element relative to the complete array.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ElementLayout {
    pub type_id: DieId,
    pub byte_offset: u64,
    pub byte_size: u64,
}

/// ELF-level target evidence. ELF class alone is not a pointer ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArtifactContext {
    pub elf_address_bytes: u8,
    pub machine: u16,
    pub flags: u32,
    pub byte_order: ByteOrder,
}

/// Raw evidence for a defining compilation unit, not an inferred ABI profile.
/// Kept once per unit instead of repeating compiler strings on every DIE.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompilationContext<'a> {
    pub root: DieId,
    pub dwarf_version: u16,
    pub address_size: u8,
    pub language: Fact<u16>,
    pub producer: Fact<&'a [u8]>,
}

/// All parsed entries, including scopes and unresolved types, in DIE order.
#[derive(Debug)]
pub struct Catalog<'a> {
    source: &'a [u8],
    limits: Limits,
    nodes: Vec<Node<'a>>,
    variable_index: Vec<usize>,
    type_index: Vec<usize>,
    byte_order: ByteOrder,
    artifact: ArtifactContext,
    units: Vec<CompilationContext<'a>>,
}

fn number(entry: &Entry<'_, '_, '_>, attr: gimli::DwAt) -> Result<Fact<Number>, Error> {
    Ok(match entry.attr_value(attr)? {
        None => Fact::Missing,
        Some(AttributeValue::Sdata(value)) => Fact::Value(Number::Signed(value)),
        Some(value) => value.udata_value().map_or(Fact::Unsupported, |value| {
            Fact::Value(Number::Unsigned(value))
        }),
    })
}

// DWARF2 commonly represents a constant member offset as a block containing
// DW_OP_plus_uconst. Evaluate only this single relative operation.
fn member_offset(
    entry: &Entry<'_, '_, '_>,
    unit: &gimli::Unit<Slice<'_>>,
) -> Result<Fact<Number>, Error> {
    let Some(value) = entry.attr_value(gimli::DW_AT_data_member_location)? else {
        return Ok(Fact::Missing);
    };
    let expression = match value {
        AttributeValue::Block(reader) => gimli::Expression(reader),
        AttributeValue::Exprloc(expression) => expression,
        _ => return number(entry, gimli::DW_AT_data_member_location),
    };
    let mut ops = expression.operations(unit.encoding());
    let Some(gimli::Operation::PlusConstant { value }) = ops.next()? else {
        return Ok(Fact::Unsupported);
    };
    if ops.next()?.is_some() {
        return Ok(Fact::Unsupported);
    }
    Ok(Fact::Value(Number::Unsigned(value)))
}

fn constant(entry: &Entry<'_, '_, '_>) -> Result<(Fact<Number>, Option<u8>), Error> {
    Ok(match entry.attr_value_raw(gimli::DW_AT_const_value)? {
        None => (Fact::Missing, None),
        Some(AttributeValue::Data1(value)) => {
            (Fact::Value(Number::Unsigned(u64::from(value))), Some(8))
        }
        Some(AttributeValue::Data2(value)) => {
            (Fact::Value(Number::Unsigned(u64::from(value))), Some(16))
        }
        Some(AttributeValue::Data4(value)) => {
            (Fact::Value(Number::Unsigned(u64::from(value))), Some(32))
        }
        Some(AttributeValue::Data8(value)) => (Fact::Value(Number::Unsigned(value)), Some(64)),
        Some(AttributeValue::Sdata(value)) => (Fact::Value(Number::Signed(value)), None),
        Some(AttributeValue::Udata(value)) => (Fact::Value(Number::Unsigned(value)), None),
        Some(_) => (Fact::Unsupported, None),
    })
}

fn type_ref(
    entry: &Entry<'_, '_, '_>,
    unit: &gimli::Unit<Slice<'_>>,
) -> Result<Fact<DieId>, Error> {
    Ok(match entry.attr_value(gimli::DW_AT_type)? {
        None => Fact::Missing,
        Some(AttributeValue::UnitRef(offset)) => offset
            .to_debug_info_offset(&unit.header)
            .map_or(Fact::Unsupported, |offset| Fact::Value(DieId(offset.0))),
        Some(AttributeValue::DebugInfoRef(offset)) => Fact::Value(DieId(offset.0)),
        Some(_) => Fact::Unsupported,
    })
}

/// The entry whose name, type and scope this one inherits.
fn completed_entry(
    entry: &Entry<'_, '_, '_>,
    unit: &gimli::Unit<Slice<'_>>,
) -> Result<Option<DieId>, Error> {
    for attribute in [gimli::DW_AT_specification, gimli::DW_AT_abstract_origin] {
        match entry.attr_value(attribute)? {
            Some(AttributeValue::UnitRef(offset)) => {
                return Ok(offset
                    .to_debug_info_offset(&unit.header)
                    .map(|offset| DieId(offset.0)));
            }
            Some(AttributeValue::DebugInfoRef(offset)) => return Ok(Some(DieId(offset.0))),
            _ => {}
        }
    }
    Ok(None)
}

fn location(
    entry: &Entry<'_, '_, '_>,
    dwarf: &Dwarf<Slice<'_>>,
    unit: &gimli::Unit<Slice<'_>>,
    absolute: bool,
) -> Result<Location, Error> {
    let Some(value) = entry.attr_value(gimli::DW_AT_location)? else {
        return Ok(Location::Missing);
    };
    let expression = match value {
        AttributeValue::Block(reader) if unit.encoding().version <= 3 => gimli::Expression(reader),
        AttributeValue::Exprloc(expression) => expression,
        _ => return Ok(Location::DynamicOrUnsupported),
    };
    let mut ops = expression.operations(unit.encoding());
    let address = match ops.next()? {
        Some(gimli::Operation::Address { address }) => address,
        // Clang writes DWARF 5 addresses once, in a table.
        Some(gimli::Operation::AddressIndex { index }) => match dwarf.address(unit, index) {
            Ok(address) => address,
            // Without the table only this variable has no address.
            Err(_) => return Ok(Location::DynamicOrUnsupported),
        },
        _ => return Ok(Location::DynamicOrUnsupported),
    };
    if ops.next()?.is_some() {
        return Ok(Location::DynamicOrUnsupported);
    }
    Ok(if absolute {
        Location::StaticCandidate(address)
    } else {
        Location::RelocationRequired(address)
    })
}

fn section_name(names: &[u8], offset: usize) -> Result<&[u8], Error> {
    let tail = names.get(offset..).ok_or(Error::InvalidSectionNames)?;
    let len = memchr::memchr(0, &tail[..tail.len().min(4096)]).ok_or(Error::InvalidSectionNames)?;
    Ok(&tail[..len])
}

// Validate referenced string pools in one linear pass before gimli can scan
// any suffix (including compilation-unit names and compilation directories).
fn validate_string_pool(data: &[u8], limit: usize) -> Result<(), Error> {
    let mut remaining = data;
    while !remaining.is_empty() {
        // Preserve the work ceiling even for a malformed, very long string.
        let scan = remaining.len().min(limit.saturating_add(1));
        match memchr::memchr(0, &remaining[..scan]) {
            Some(end) => remaining = &remaining[end + 1..],
            None if remaining.len() > limit => return Err(Error::LimitExceeded),
            None => return Err(Error::UnterminatedStringPool),
        }
    }
    Ok(())
}

fn debug_sections<'a>(elf: &ElfHeader<'a>, limits: Limits) -> Result<DebugSections<'a>, Error> {
    let mut sections = Vec::new();
    if elf.sh_count == 0 {
        return Ok(sections);
    }
    let names_index = elf.reader.u16(match elf.reader.class {
        Class::Elf32 => 50,
        Class::Elf64 => 62,
    })?;
    if names_index == 0 || names_index == 0xffff {
        return Err(Error::InvalidSectionNames);
    }
    let names = section(elf, u64::from(names_index))?;
    if names.kind != 3 {
        return Err(Error::InvalidSectionNames);
    }
    let names = elf.reader.range(names.offset, names.size)?;
    if names.first() != Some(&0) || names.last() != Some(&0) {
        return Err(Error::InvalidSectionNames);
    }
    let mut bytes_left = limits.max_debug_bytes;
    for index in 1..elf.sh_count {
        let header = elf.sh_offset + index * elf.sh_size;
        let name = section_name(names, elf.reader.u32(header)? as usize)?;
        // Macro, frame and other unused debug sections do not contribute to
        // symbol/type resolution or the caller's parsing budget.
        let relevant = |name: &[u8]| {
            matches!(
                name,
                b".debug_abbrev"
                    | b".debug_addr"
                    | b".debug_aranges"
                    | b".debug_info"
                    | b".debug_line"
                    | b".debug_line_str"
                    | b".debug_loc"
                    | b".debug_loclists"
                    | b".debug_ranges"
                    | b".debug_rnglists"
                    | b".debug_str"
                    | b".debug_str_offsets"
                    | b".debug_types"
            )
        };
        if let Some(suffix) = name.strip_prefix(b".zdebug_") {
            // GNU compressed names omit the leading dot of the section stem.
            if matches!(
                suffix,
                b"abbrev"
                    | b"addr"
                    | b"aranges"
                    | b"info"
                    | b"line"
                    | b"line_str"
                    | b"loc"
                    | b"loclists"
                    | b"ranges"
                    | b"rnglists"
                    | b"str"
                    | b"str_offsets"
                    | b"types"
            ) {
                return Err(Error::CompressedDebugSection);
            }
            continue;
        }
        if !relevant(name) {
            continue;
        }
        let info = section(elf, index)?;
        if info.flags & 0x800 != 0 {
            return Err(Error::CompressedDebugSection);
        }
        if info.kind != 1 {
            return Err(Error::InvalidSectionNames);
        }
        let data = elf.reader.range(info.offset, info.size)?;
        bytes_left = bytes_left
            .checked_sub(data.len())
            .ok_or(Error::LimitExceeded)?;
        if matches!(name, b".debug_str" | b".debug_line_str") {
            validate_string_pool(data, limits.max_name_bytes)?;
        }
        if sections.iter().any(|(previous, _)| *previous == name) {
            return Err(Error::DuplicateDebugSection);
        }
        sections
            .try_reserve(1)
            .map_err(|_| Error::AllocationFailed)?;
        sections.push((name, data));
    }
    Ok(sections)
}

impl<'a> Catalog<'a> {
    /// Parses linked, uncompressed DWARF 2–5 compilation units from ELF.
    /// No split/supplementary units, relocations or expression evaluation.
    pub fn parse(bytes: &'a [u8], limits: Limits) -> Result<Self, Error> {
        let elf = parse_elf(bytes)?;
        if elf.file_type == 1 {
            return Err(Error::RelocatableElf);
        }
        let sections = debug_sections(&elf, limits)?;
        let endian = match elf.reader.order {
            ByteOrder::LittleEndian => RunTimeEndian::Little,
            ByteOrder::BigEndian => RunTimeEndian::Big,
        };
        let dwarf = Dwarf::load(|id| {
            let data = sections
                .iter()
                .find(|(name, _)| *name == id.name().as_bytes())
                .map_or(&[][..], |(_, data)| *data);
            Ok::<_, Error>(EndianSlice::new(data, endian))
        })?;
        let mut catalog = Self {
            source: bytes,
            limits,
            nodes: Vec::new(),
            variable_index: Vec::new(),
            type_index: Vec::new(),
            byte_order: elf.reader.order,
            artifact: ArtifactContext {
                elf_address_bytes: match elf.reader.class {
                    Class::Elf32 => 4,
                    Class::Elf64 => 8,
                },
                machine: elf.reader.u16(18)?,
                flags: elf.reader.u32(match elf.reader.class {
                    Class::Elf32 => 36,
                    Class::Elf64 => 48,
                })?,
                byte_order: elf.reader.order,
            },
            units: Vec::new(),
        };
        let mut units = dwarf.units();
        let mut units_left = limits.max_units;
        let mut names_left = limits.max_total_name_bytes;
        // Definitions that complete another entry, as (node index, target).
        let mut completions: Vec<(usize, DieId)> = Vec::new();
        while let Some(header) = units.next()? {
            units_left = units_left.checked_sub(1).ok_or(Error::LimitExceeded)?;
            if !matches!(
                header.type_(),
                UnitType::Compilation | UnitType::Partial | UnitType::Type { .. }
            ) {
                return Err(Error::UnsupportedUnit);
            }
            let unit = dwarf.unit(header)?;
            if unit.dwo_id.is_some() {
                return Err(Error::UnsupportedUnit);
            }
            let mut entries = unit.entries();
            let mut stack: Vec<usize> = Vec::new();
            let mut depth = 0isize;
            while let Some((delta, entry)) = entries.next_dfs()? {
                depth = depth.checked_add(delta).ok_or(Error::InvalidTree)?;
                let level = usize::try_from(depth).map_err(|_| Error::InvalidTree)?;
                if level > limits.max_depth || catalog.nodes.len() >= limits.max_entries {
                    return Err(Error::LimitExceeded);
                }
                if level > stack.len() || (level == 0 && !stack.is_empty()) {
                    return Err(Error::InvalidTree);
                }
                while stack.len() > level {
                    let index = stack.pop().ok_or(Error::InvalidTree)?;
                    catalog.nodes[index].subtree_end = catalog.nodes.len();
                }
                let id = DieId(
                    entry
                        .offset()
                        .to_debug_info_offset(&unit.header)
                        .ok_or(Error::UnsupportedUnit)?
                        .0,
                );
                if catalog.nodes.last().is_some_and(|node| node.id >= id) {
                    return Err(Error::InvalidTree);
                }
                let parent = stack.last().map(|&index| catalog.nodes[index].id);
                let name = if let Some(value) = entry.attr_value(gimli::DW_AT_name)? {
                    let value = dwarf.attr_string(&unit, value)?.slice();
                    if value.len() > limits.max_name_bytes {
                        return Err(Error::LimitExceeded);
                    }
                    names_left = names_left
                        .checked_sub(value.len())
                        .ok_or(Error::LimitExceeded)?;
                    Some(value)
                } else {
                    None
                };
                let encoding = match entry.attr_value(gimli::DW_AT_encoding)? {
                    None => Fact::Missing,
                    Some(AttributeValue::Encoding(value)) => Fact::Value(u16::from(value.0)),
                    Some(_) => Fact::Unsupported,
                };
                let endianity = match entry.attr_value(gimli::DW_AT_endianity)? {
                    None => Fact::Missing,
                    Some(AttributeValue::Endianity(value)) => Fact::Value(u16::from(value.0)),
                    Some(_) => Fact::Unsupported,
                };
                let declaration = match entry.attr_value(gimli::DW_AT_declaration)? {
                    None => Fact::Missing,
                    Some(AttributeValue::Flag(value)) => Fact::Value(value),
                    Some(_) => Fact::Unsupported,
                };
                let ordering = match entry.attr_value(gimli::DW_AT_ordering)? {
                    None => Fact::Missing,
                    Some(AttributeValue::Ordering(value)) => Fact::Value(u16::from(value.0)),
                    Some(_) => Fact::Unsupported,
                };
                let language = match entry.attr_value(gimli::DW_AT_language)? {
                    None => Fact::Missing,
                    Some(AttributeValue::Language(value)) => Fact::Value(value.0),
                    Some(_) => Fact::Unsupported,
                };
                if parent.is_none() {
                    let producer = match entry.attr_value(gimli::DW_AT_producer)? {
                        None => Fact::Missing,
                        Some(value) => match dwarf.attr_string(&unit, value) {
                            Ok(value) => {
                                let value = value.slice();
                                if value.len() > limits.max_name_bytes {
                                    return Err(Error::LimitExceeded);
                                }
                                names_left = names_left
                                    .checked_sub(value.len())
                                    .ok_or(Error::LimitExceeded)?;
                                Fact::Value(value)
                            }
                            Err(_) => Fact::Unsupported,
                        },
                    };
                    catalog
                        .units
                        .try_reserve(1)
                        .map_err(|_| Error::AllocationFailed)?;
                    catalog.units.push(CompilationContext {
                        root: id,
                        dwarf_version: unit.encoding().version,
                        address_size: unit.encoding().address_size,
                        language,
                        producer,
                    });
                }
                let (constant, constant_bits) = constant(entry)?;
                let node = Node {
                    id,
                    parent,
                    kind: kind(entry.tag()),
                    name,
                    type_ref: type_ref(entry, &unit)?,
                    byte_size: number(entry, gimli::DW_AT_byte_size)?,
                    member_offset: member_offset(entry, &unit)?,
                    bit_size: number(entry, gimli::DW_AT_bit_size)?,
                    data_bit_offset: number(entry, gimli::DW_AT_data_bit_offset)?,
                    legacy_bit_offset: number(entry, gimli::DW_AT_bit_offset)?,
                    lower_bound: number(entry, gimli::DW_AT_lower_bound)?,
                    upper_bound: number(entry, gimli::DW_AT_upper_bound)?,
                    count: number(entry, gimli::DW_AT_count)?,
                    byte_stride: number(entry, gimli::DW_AT_byte_stride)?,
                    bit_stride: number(entry, gimli::DW_AT_bit_stride)?,
                    constant,
                    constant_bits,
                    encoding,
                    endianity,
                    declaration,
                    address_class: number(entry, gimli::DW_AT_address_class)?,
                    ordering,
                    language,
                    address_size: unit.encoding().address_size,
                    dwarf_version: unit.encoding().version,
                    alignment: number(entry, gimli::DW_AT_alignment)?,
                    location: location(entry, &dwarf, &unit, elf.file_type == 2)?,
                    subtree_end: 0,
                };
                catalog
                    .nodes
                    .try_reserve(1)
                    .map_err(|_| Error::AllocationFailed)?;
                stack.try_reserve(1).map_err(|_| Error::AllocationFailed)?;
                if node.kind == Kind::Variable && node.name.is_none() {
                    if let Some(target) = completed_entry(entry, &unit)? {
                        completions
                            .try_reserve(1)
                            .map_err(|_| Error::AllocationFailed)?;
                        completions.push((catalog.nodes.len(), target));
                    }
                }
                stack.push(catalog.nodes.len());
                catalog.nodes.push(node);
            }
            while let Some(index) = stack.pop() {
                catalog.nodes[index].subtree_end = catalog.nodes.len();
            }
        }
        catalog.complete_declarations(&completions);
        catalog.variable_index = catalog.index_names(|kind| kind == Kind::Variable)?;
        catalog.type_index = catalog.index_names(|kind| {
            matches!(
                kind,
                Kind::Structure
                    | Kind::Class
                    | Kind::Union
                    | Kind::Typedef
                    | Kind::BaseType
                    | Kind::Enumeration
            )
        })?;
        Ok(catalog)
    }

    /// Moves the static location of unnamed defining entries to the named
    /// entry they complete.
    ///
    /// For `extern T x;` in a header followed by `T x;`, compilers emit a
    /// named declaration without a location, and a definition that has the
    /// location but refers to the declaration for its name and scope. Both
    /// describe one object. Contradictory definitions stay unavailable.
    fn complete_declarations(&mut self, completions: &[(usize, DieId)]) {
        let targets: std::collections::HashMap<DieId, DieId> = completions
            .iter()
            .map(|&(index, target)| (self.nodes[index].id, target))
            .collect();
        for &(index, mut target) in completions {
            let location = self.nodes[index].location;
            if !matches!(
                location,
                Location::StaticCandidate(_) | Location::RelocationRequired(_)
            ) {
                continue;
            }
            // Link-time optimization adds one more indirection.
            for _ in 0..8 {
                match targets.get(&target) {
                    Some(&next) => target = next,
                    None => break,
                }
            }
            let Ok(named) = self.nodes.binary_search_by_key(&target, |node| node.id) else {
                continue;
            };
            if self.nodes[named].kind != Kind::Variable || self.nodes[named].name.is_none() {
                continue;
            }
            let definition = self.nodes[index].clone();
            let node = &mut self.nodes[named];
            node.location = match node.location {
                Location::Missing => location,
                known if known == location => known,
                _ => Location::DynamicOrUnsupported,
            };
            if node.declaration == Fact::Value(true) {
                node.declaration = Fact::Missing;
            }
            // The definition may complete the type (`extern int a[];`).
            if definition.type_ref != Fact::Missing {
                node.type_ref = definition.type_ref;
            }
            if definition.address_class != Fact::Missing {
                node.address_class = definition.address_class;
            }
            if definition.endianity != Fact::Missing {
                node.endianity = definition.endianity;
            }
        }
    }

    /// Positions of all named entries of the chosen kinds in name/DIE order.
    fn index_names(&self, wanted: impl Fn(Kind) -> bool) -> Result<Vec<usize>, Error> {
        let named = |node: &Node<'_>| wanted(node.kind) && node.name.is_some();
        let mut index = Vec::new();
        index
            .try_reserve_exact(self.nodes.iter().filter(|node| named(node)).count())
            .map_err(|_| Error::AllocationFailed)?;
        index.extend(
            self.nodes
                .iter()
                .enumerate()
                .filter(|(_, node)| named(node))
                .map(|(position, _)| position),
        );
        index.sort_unstable_by(|&a: &usize, &b: &usize| {
            self.nodes[a]
                .name
                .cmp(&self.nodes[b].name)
                .then(self.nodes[a].id.cmp(&self.nodes[b].id))
        });
        Ok(index)
    }

    /// Entries of a name index with exactly this name.
    fn named<'b>(
        &'b self,
        index: &'b [usize],
        name: &[u8],
    ) -> impl Iterator<Item = &'b Node<'a>> + 'b {
        let start = index.partition_point(|&at| self.nodes[at].name < Some(name));
        let end = index.partition_point(|&at| self.nodes[at].name <= Some(name));
        index[start..end].iter().map(move |&at| &self.nodes[at])
    }

    /// A prepared catalog may only be reused with its exact immutable input
    /// and the same caller policy. Equal build IDs alone are not sufficient.
    pub fn matches_source(&self, bytes: &[u8], limits: Limits) -> bool {
        std::ptr::eq(self.source, bytes) && self.limits == limits
    }

    /// Named variables in deterministic name/DIE order, without scanning types.
    pub fn named_variables(&self) -> impl Iterator<Item = &Node<'a>> {
        self.variable_index.iter().map(|&index| &self.nodes[index])
    }

    /// Target byte order, not the host byte order.
    #[must_use]
    pub const fn byte_order(&self) -> ByteOrder {
        self.byte_order
    }

    /// Raw ELF target evidence, independent of GNU build identity.
    pub const fn artifact_context(&self) -> ArtifactContext {
        self.artifact
    }

    /// Lookup raw per-unit compiler evidence by its artifact-local root DIE.
    pub fn compilation_context(&self, root: DieId) -> Option<&CompilationContext<'a>> {
        self.units
            .binary_search_by_key(&root, |context| context.root)
            .ok()
            .map(|index| &self.units[index])
    }

    /// Compiler evidence of all units, in artifact order.
    #[must_use]
    pub fn units(&self) -> &[CompilationContext<'a>] {
        &self.units
    }

    /// Evidence of the unit an entry belongs to.
    #[must_use]
    pub fn unit_of(&self, id: DieId) -> Option<&CompilationContext<'a>> {
        let end = self.units.partition_point(|unit| unit.root <= id);
        end.checked_sub(1).map(|index| &self.units[index])
    }

    /// An empty result means no supported .debug_info entries were present.
    #[must_use]
    pub fn nodes(&self) -> &[Node<'a>] {
        &self.nodes
    }

    /// O(log n) artifact-local DIE lookup.
    #[must_use]
    pub fn get(&self, id: DieId) -> Option<&Node<'a>> {
        self.nodes
            .binary_search_by_key(&id, |node| node.id)
            .ok()
            .map(|index| &self.nodes[index])
    }

    /// Lazy direct children; descendants are skipped without expanding arrays.
    pub fn children(&self, id: DieId) -> impl Iterator<Item = &Node<'a>> {
        let index = self.nodes.binary_search_by_key(&id, |node| node.id).ok();
        let (mut next, end) =
            index.map_or((0, 0), |index| (index + 1, self.nodes[index].subtree_end));
        std::iter::from_fn(move || {
            if next >= end {
                return None;
            }
            let node = &self.nodes[next];
            next = node.subtree_end;
            Some(node)
        })
    }

    /// Returns all exact-name variable matches, including unavailable ones.
    /// Lookup uses O(log n + matches) index comparisons, in DIE order.
    pub fn variables<'b>(&'b self, name: &[u8]) -> impl Iterator<Item = &'b Node<'a>> + 'b {
        self.named(&self.variable_index, name)
    }

    /// Named types in deterministic name/DIE order, including declarations.
    pub fn named_types(&self) -> impl Iterator<Item = &Node<'a>> {
        self.type_index.iter().map(|&index| &self.nodes[index])
    }

    /// Returns all types with this exact name, aliases and declarations
    /// included, like [`Self::variables`].
    pub fn types<'b>(&'b self, name: &[u8]) -> impl Iterator<Item = &'b Node<'a>> + 'b {
        self.named(&self.type_index, name)
    }

    /// Unwraps only aliases and qualifiers, never a pointer or reference.
    pub fn underlying_type(&self, id: DieId) -> Result<&Node<'a>, ResolveError> {
        let mut current = id;
        for _ in 0..64 {
            let node = self.get(current).ok_or(ResolveError::Missing)?;
            match node.kind {
                Kind::Typedef | Kind::Const | Kind::Volatile | Kind::Restrict => {
                    let Fact::Value(next) = node.type_ref else {
                        return Err(ResolveError::Unsupported);
                    };
                    current = next;
                }
                _ => return Ok(node),
            }
        }
        Err(ResolveError::ReferenceCycleOrLimit)
    }

    /// Readable name of a type, for example `Node *`, `uint16_t[3]` or
    /// `unnamed struct`. A dimension that is not known is `[]`.
    /// Qualifiers are left out and a missing type is `void`. It is only for
    /// display and never identifies a type.
    #[must_use]
    pub fn type_label(&self, reference: Fact<DieId>) -> String {
        let mut reference = reference;
        // Pointers and dimensions around the named type, outermost first.
        let mut parts: Vec<String> = Vec::new();
        let label = |name: &str, parts: &[String]| {
            let mut label = name.to_owned();
            for part in parts.iter().rev() {
                if !part.starts_with('[') && !label.ends_with(['*', '&']) {
                    label.push(' ');
                }
                label.push_str(part);
            }
            label
        };
        for _ in 0..16 {
            let id = match reference {
                Fact::Value(id) => id,
                Fact::Missing => return label("void", &parts),
                Fact::Unsupported => break,
            };
            let Some(node) = self.get(id) else { break };
            match node.kind {
                Kind::Const | Kind::Volatile | Kind::Restrict => {}
                Kind::Pointer => parts.push("*".into()),
                Kind::Reference => parts.push("&".into()),
                Kind::Array if node.name.is_none() => {
                    let extents = self.array_extents(id).unwrap_or_default();
                    let mut dimensions: String =
                        extents.iter().map(|extent| format!("[{extent}]")).collect();
                    if dimensions.is_empty() {
                        dimensions.push_str("[]");
                    }
                    match parts.last_mut() {
                        Some(outer) if outer.starts_with('[') => outer.push_str(&dimensions),
                        _ => parts.push(dimensions),
                    }
                }
                kind => {
                    let name = match (node.name, kind) {
                        (Some(name), _) => String::from_utf8_lossy(name),
                        (None, Kind::Structure) => "unnamed struct".into(),
                        (None, Kind::Class) => "unnamed class".into(),
                        (None, Kind::Union) => "unnamed union".into(),
                        (None, Kind::Enumeration) => "unnamed enum".into(),
                        (None, Kind::SUBROUTINE) => "function".into(),
                        _ => break,
                    };
                    return label(&name, &parts);
                }
            }
            reference = node.type_ref;
        }
        label("unknown", &parts)
    }

    /// Returns a supported type's target byte size, including packed arrays
    /// whose total size is represented by dimensions rather than DW_AT_byte_size.
    pub fn type_byte_size(&self, id: DieId) -> Result<u64, ResolveError> {
        self.type_byte_size_at(id, 0)
    }

    fn type_byte_size_at(&self, id: DieId, depth: usize) -> Result<u64, ResolveError> {
        if depth >= 64 {
            return Err(ResolveError::ReferenceCycleOrLimit);
        }
        let node = self.underlying_type(id)?;
        if node.kind != Kind::Array {
            return size(node);
        }
        if is_declaration(node) || node.bit_stride != Fact::Missing {
            return Err(ResolveError::Unsupported);
        }
        let Fact::Value(element) = node.type_ref else {
            return Err(ResolveError::Unsupported);
        };
        let element_size = self.type_byte_size_at(element, depth + 1)?;
        if node.byte_stride != Fact::Missing
            && !matches!(node.byte_stride, Fact::Value(value) if value.nonnegative() == Some(element_size))
        {
            return Err(ResolveError::Unsupported);
        }
        let c_language = self.c_language(node)?;
        let mut total = element_size;
        let mut count = 0usize;
        for dimension in self.children(node.id) {
            if dimension.kind != Kind::Subrange {
                continue;
            }
            if dimension.bit_stride != Fact::Missing || dimension.byte_stride != Fact::Missing {
                return Err(ResolveError::Unsupported);
            }
            total = total
                .checked_mul(dimension_length(dimension, c_language)?)
                .ok_or(ResolveError::InvalidBounds)?;
            count += 1;
        }
        if count == 0 || total == 0 {
            return Err(ResolveError::InvalidBounds);
        }
        if node.byte_size != Fact::Missing && size(node)? != total {
            return Err(ResolveError::InvalidBounds);
        }
        Ok(total)
    }

    /// Returns packed dimensions in selector order, including all subranges of
    /// this array DIE. A nested array type has its own separate selector step.
    /// This preserves shape changes even if the total size stays unchanged.
    pub fn array_extents(&self, id: DieId) -> Result<Vec<u64>, ResolveError> {
        let array = self.underlying_type(id)?;
        if array.kind != Kind::Array {
            return Err(ResolveError::Unsupported);
        }
        let c_language = self.c_language(array)?;
        let mut lengths = Vec::new();
        const MAX_RANK: usize = 32;
        for dimension in self.children(array.id).filter(|n| n.kind == Kind::Subrange) {
            if lengths.len() == MAX_RANK {
                return Err(ResolveError::ReferenceCycleOrLimit);
            }
            lengths.push(dimension_length(dimension, c_language)?);
        }
        // Validate strides, ordering, nonzero bounds and checked size with the
        // exact resolver used for the binding itself. No elements are expanded.
        self.array_element_layout(array.id, &[0; MAX_RANK][..lengths.len()])?;
        Ok(lengths)
    }

    /// Resolves a packed fixed-size array element by zero-based ordinals.
    ///
    /// The caller supplies one ordinal per DWARF subrange, not a language-level
    /// index. Only explicit row/column ordering or the C/C++ default is used.
    /// Dynamic bounds, non-packed strides and inconsistent sizes fail closed.
    pub fn array_element_layout(
        &self,
        id: DieId,
        ordinals: &[u64],
    ) -> Result<ElementLayout, ResolveError> {
        let array = self.underlying_type(id)?;
        if array.kind != Kind::Array || is_declaration(array) {
            return Err(ResolveError::Unsupported);
        }
        let Fact::Value(type_id) = array.type_ref else {
            return Err(ResolveError::Unsupported);
        };
        let byte_size = self.type_byte_size(type_id)?;
        if array.bit_stride != Fact::Missing {
            return Err(ResolveError::Unsupported);
        }
        if array.byte_stride != Fact::Missing
            && !matches!(array.byte_stride, Fact::Value(value) if value.nonnegative() == Some(byte_size))
        {
            return Err(ResolveError::Unsupported);
        }
        let c_language = self.c_language(array)?;
        let mut count = 0usize;
        let mut total = 1u64;
        let mut row_major = 0u64;
        let mut column_major = 0u64;
        for dimension in self.children(array.id) {
            if dimension.kind != Kind::Subrange {
                continue;
            }
            if dimension.bit_stride != Fact::Missing || dimension.byte_stride != Fact::Missing {
                return Err(ResolveError::Unsupported);
            }
            let ordinal = *ordinals.get(count).ok_or(ResolveError::InvalidBounds)?;
            let length = dimension_length(dimension, c_language)?;
            if ordinal >= length {
                return Err(ResolveError::InvalidBounds);
            }
            row_major = row_major
                .checked_mul(length)
                .and_then(|offset| offset.checked_add(ordinal))
                .ok_or(ResolveError::InvalidBounds)?;
            column_major = ordinal
                .checked_mul(total)
                .and_then(|offset| offset.checked_add(column_major))
                .ok_or(ResolveError::InvalidBounds)?;
            total = total
                .checked_mul(length)
                .ok_or(ResolveError::InvalidBounds)?;
            count += 1;
        }
        if count == 0 || count != ordinals.len() {
            return Err(ResolveError::InvalidBounds);
        }
        let offset = match array.ordering {
            Fact::Value(0) => row_major,
            Fact::Value(1) => column_major,
            Fact::Missing if count == 1 || c_language => row_major,
            _ => return Err(ResolveError::Unsupported),
        };
        let total_size = total
            .checked_mul(byte_size)
            .ok_or(ResolveError::InvalidBounds)?;
        if array.byte_size != Fact::Missing && size(array)? != total_size {
            return Err(ResolveError::InvalidBounds);
        }
        let byte_offset = offset
            .checked_mul(byte_size)
            .ok_or(ResolveError::InvalidBounds)?;
        Ok(ElementLayout {
            type_id,
            byte_offset,
            byte_size,
        })
    }

    /// True if the nearest enclosing unit declares a C or C++ language.
    pub fn c_language(&self, node: &Node<'a>) -> Result<bool, ResolveError> {
        let mut node = node;
        for _ in 0..=128 {
            if let Fact::Value(language) = node.language {
                return Ok([
                    gimli::DW_LANG_C89.0,
                    gimli::DW_LANG_C.0,
                    gimli::DW_LANG_C_plus_plus.0,
                    gimli::DW_LANG_C99.0,
                    gimli::DW_LANG_C11.0,
                    gimli::DW_LANG_C_plus_plus_03.0,
                    gimli::DW_LANG_C_plus_plus_11.0,
                    gimli::DW_LANG_C_plus_plus_14.0,
                    gimli::DW_LANG_C_plus_plus_17.0,
                    gimli::DW_LANG_C_plus_plus_20.0,
                    gimli::DW_LANG_C17.0,
                ]
                .contains(&language));
            }
            let Some(parent) = node.parent else {
                return Ok(false);
            };
            node = self.get(parent).ok_or(ResolveError::Missing)?;
        }
        Err(ResolveError::ReferenceCycleOrLimit)
    }

    /// Computes a non-bitfield member's byte range from explicit target layout.
    /// No union offset, dynamic expression, missing size, or type is guessed.
    pub fn member_layout(&self, owner: DieId, name: &[u8]) -> Result<MemberLayout, ResolveError> {
        let owner = self.underlying_type(owner)?;
        if !matches!(owner.kind, Kind::Structure | Kind::Class | Kind::Union)
            || is_declaration(owner)
        {
            return Err(ResolveError::Unsupported);
        }
        let mut members = self
            .children(owner.id)
            .filter(|node| node.kind == Kind::Member && node.name == Some(name));
        let member = members.next().ok_or(ResolveError::Missing)?;
        if members.next().is_some() {
            return Err(ResolveError::Ambiguous);
        }
        self.member_layout_by_id(owner.id, member.id)
    }

    /// Checked byte layout of a direct member, including unnamed members.
    pub fn member_layout_by_id(
        &self,
        owner: DieId,
        member: DieId,
    ) -> Result<MemberLayout, ResolveError> {
        let owner = self.underlying_type(owner)?;
        if !matches!(owner.kind, Kind::Structure | Kind::Class | Kind::Union)
            || is_declaration(owner)
        {
            return Err(ResolveError::Unsupported);
        }
        let owner_size = self.type_byte_size(owner.id)?;
        let member = self.get(member).ok_or(ResolveError::Missing)?;
        if member.parent != Some(owner.id) || member.kind != Kind::Member {
            return Err(ResolveError::Unsupported);
        }
        if is_declaration(member)
            || member.bit_size != Fact::Missing
            || member.data_bit_offset != Fact::Missing
            || member.legacy_bit_offset != Fact::Missing
            || member.address_class != Fact::Missing
            || member.endianity != Fact::Missing
        {
            return Err(ResolveError::Unsupported);
        }
        let Fact::Value(type_id) = member.type_ref else {
            return Err(ResolveError::Unsupported);
        };
        let byte_size = self.type_byte_size(type_id)?;
        if member.byte_size != Fact::Missing
            && !matches!(member.byte_size, Fact::Value(value) if value.nonnegative() == Some(byte_size))
        {
            return Err(ResolveError::Unsupported);
        }
        let byte_offset = match member_start(owner, member) {
            Fact::Value(value) => value.nonnegative().ok_or(ResolveError::InvalidBounds)?,
            _ => return Err(ResolveError::Unsupported),
        };
        if !byte_offset
            .checked_add(byte_size)
            .is_some_and(|end| end <= owner_size)
        {
            return Err(ResolveError::InvalidBounds);
        }
        Ok(MemberLayout {
            member: member.id,
            type_id,
            byte_offset,
            byte_size,
        })
    }
}

/// Offset of a member in its record. Every member of a union starts at the
/// union, so compilers may leave the offset out there (DWARF 5, 5.7.6).
#[must_use]
pub fn member_start(owner: &Node<'_>, member: &Node<'_>) -> Fact<Number> {
    match member.member_offset {
        Fact::Missing if owner.kind == Kind::Union => Fact::Value(Number::Unsigned(0)),
        offset => offset,
    }
}

/// True for declarations and unsupported declaration attributes.
#[must_use]
pub fn is_declaration(node: &Node<'_>) -> bool {
    matches!(node.declaration, Fact::Value(true) | Fact::Unsupported)
}

/// Explicit nonzero byte size, or the address size of a plain pointer.
pub fn size(node: &Node<'_>) -> Result<u64, ResolveError> {
    if is_declaration(node) {
        return Err(ResolveError::Unsupported);
    }
    match node.byte_size {
        Fact::Value(value) => value
            .nonnegative()
            .filter(|&value| value != 0)
            .ok_or(ResolveError::InvalidBounds),
        Fact::Missing
            if matches!(node.kind, Kind::Pointer | Kind::Reference)
                && node.address_class == Fact::Missing
                && matches!(node.address_size, 1 | 2 | 4 | 8) =>
        {
            Ok(u64::from(node.address_size))
        }
        _ => Err(ResolveError::Unsupported),
    }
}

/// Element count of one array subrange from count or bounds.
pub fn dimension_length(node: &Node<'_>, c_language: bool) -> Result<u64, ResolveError> {
    let count = match node.count {
        Fact::Value(value) => Some(value.nonnegative().ok_or(ResolveError::InvalidBounds)?),
        Fact::Missing => None,
        Fact::Unsupported => return Err(ResolveError::Unsupported),
    };
    let lower = match node.lower_bound {
        Fact::Value(value) => Some(wide_number(value)),
        Fact::Missing if c_language => Some(0),
        Fact::Missing => None,
        Fact::Unsupported => return Err(ResolveError::Unsupported),
    };
    let from_bounds = match (lower, node.upper_bound) {
        (Some(lower), Fact::Value(upper)) => {
            let length = wide_number(upper) - lower + 1;
            Some(u64::try_from(length).map_err(|_| ResolveError::InvalidBounds)?)
        }
        (_, Fact::Missing) | (None, Fact::Value(_)) => None,
        (_, Fact::Unsupported) => return Err(ResolveError::Unsupported),
    };
    match (count, from_bounds) {
        (Some(count), Some(bounds)) if count != bounds => Err(ResolveError::InvalidBounds),
        (Some(count), _) | (_, Some(count)) => Ok(count),
        _ => Err(ResolveError::Unsupported),
    }
}

/// Lossless signed widening of a DWARF number.
#[must_use]
pub fn wide_number(number: Number) -> i128 {
    match number {
        Number::Signed(value) => i128::from(value),
        Number::Unsigned(value) => i128::from(value),
    }
}

#[cfg(test)]
mod string_pool_tests {
    use super::*;

    #[test]
    fn bounded_scan_matches_scalar_validation() {
        fn scalar(data: &[u8], limit: usize) -> Result<(), Error> {
            let mut run = 0;
            for &byte in data {
                if byte == 0 {
                    run = 0;
                } else {
                    run += 1;
                    if run > limit {
                        return Err(Error::LimitExceeded);
                    }
                }
            }
            if run != 0 {
                return Err(Error::UnterminatedStringPool);
            }
            Ok(())
        }

        for len in 0..=8 {
            for bits in 0..(1usize << len) {
                let data: Vec<u8> = (0..len).map(|i| ((bits >> i) & 1) as u8).collect();
                for limit in 0..=9 {
                    assert_eq!(validate_string_pool(&data, limit), scalar(&data, limit));
                }
                assert_eq!(
                    validate_string_pool(&data, usize::MAX),
                    scalar(&data, usize::MAX)
                );
            }
        }
        let long = vec![b'x'; 128 * 1024];
        assert_eq!(validate_string_pool(&long, 16), Err(Error::LimitExceeded));
    }
}
