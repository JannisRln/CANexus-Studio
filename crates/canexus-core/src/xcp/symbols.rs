//! Bounded ELF symbol-table index. No DWARF types or runtime address mapping.
//!
//! Names are raw ELF string-table bytes. Duplicate names remain distinct,
//! including local symbols in separate compilation units. An ELF address
//! candidate is not an authorized XCP address.

use super::identity::{parse_elf, Class, ElfHeader, ElfIdentityError};
use super::ByteOrder;

const SHT_SYMTAB: u32 = 2;
const SHT_STRTAB: u32 = 3;
const SHT_DYNSYM: u32 = 11;
const SHF_ALLOC: u64 = 2;
const SHF_TLS: u64 = 0x400;
const SHN_LORESERVE: u16 = 0xff00;

/// Resource limits for constructing an index from untrusted artifacts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Counts all examined entries, including unnamed symbols.
    pub max_entries: usize,
    /// Maximum bytes examined per symbol name, including its terminator.
    pub max_name_bytes: usize,
    /// Cumulative name bytes examined, including repeated names.
    pub max_total_name_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entries: usize::MAX,
            max_name_bytes: usize::MAX,
            max_total_name_bytes: usize::MAX,
        }
    }
}

/// Index construction failure. Malformed files never produce partial indexes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogError {
    Elf(ElfIdentityError),
    InvalidSymbolTable,
    InvalidStringTable,
    InvalidName,
    InvalidSectionIndex,
    UnsupportedExtendedSectionIndex,
    LimitExceeded,
    AllocationFailed,
}

impl From<ElfIdentityError> for CatalogError {
    fn from(error: ElfIdentityError) -> Self {
        Self::Elf(error)
    }
}

/// Which symbol table supplied the index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableKind {
    Static,
    Dynamic,
    None,
}

/// Symbol type as declared by ELF, not a DWARF data type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymbolKind {
    Unspecified,
    Object,
    Function,
    Section,
    File,
    Common,
    ThreadLocal,
    Other(u8),
}

impl From<u8> for SymbolKind {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Unspecified,
            1 => Self::Object,
            2 => Self::Function,
            3 => Self::Section,
            4 => Self::File,
            5 => Self::Common,
            6 => Self::ThreadLocal,
            value => Self::Other(value),
        }
    }
}

/// ELF address eligibility only. Mapping, type, permissions and session
/// compatibility must still be established by the caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Location {
    /// Defined sized object inside an allocated, non-TLS section of ET_EXEC.
    StaticObject {
        address: u64,
        size: u64,
    },
    Undefined,
    RelocationRequired,
    SpecialSection,
    NotObject,
    ThreadLocal,
    NotAllocated,
    UnknownSize,
    OutsideSection,
}

/// Artifact-local identity; never persist as a cross-build logical selector.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct EntryId {
    pub table_section: u32,
    pub entry: u32,
}

/// A named ELF symbol. Data type and member layout require DWARF.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Symbol<'a> {
    pub id: EntryId,
    pub name: &'a [u8],
    pub kind: SymbolKind,
    /// Raw ELF binding and visibility bits.
    pub binding: u8,
    pub visibility: u8,
    pub section_index: u16,
    pub value: u64,
    pub size: u64,
    pub location: Location,
}

/// Exact-name lookup failure; duplicate names are never resolved by order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookupError {
    Missing,
    Ambiguous { count: usize },
}

#[derive(Clone, Copy)]
pub(super) struct Section {
    pub(super) kind: u32,
    pub(super) flags: u64,
    address: u64,
    pub(super) offset: u64,
    pub(super) size: u64,
    link: u32,
    entry_size: u64,
}

pub(super) fn section(elf: &ElfHeader<'_>, index: u64) -> Result<Section, CatalogError> {
    if index >= elf.sh_count {
        return Err(CatalogError::InvalidSectionIndex);
    }
    let at = elf.sh_offset + index * elf.sh_size;
    let r = &elf.reader;
    let (flags, address, offset, size, link, entry_size) = match r.class {
        Class::Elf32 => (8, 12, 16, 20, 24, 36),
        Class::Elf64 => (8, 16, 24, 32, 40, 56),
    };
    Ok(Section {
        kind: r.u32(at + 4)?,
        flags: r.word(at + flags)?,
        address: r.word(at + address)?,
        offset: r.word(at + offset)?,
        size: r.word(at + size)?,
        link: r.u32(at + link)?,
        entry_size: r.word(at + entry_size)?,
    })
}

fn location(elf: &ElfHeader<'_>, symbol: &Symbol<'_>) -> Result<Location, CatalogError> {
    if symbol.section_index == 0xffff {
        return Err(CatalogError::UnsupportedExtendedSectionIndex);
    }
    if symbol.section_index == 0 {
        return Ok(Location::Undefined);
    }
    if symbol.section_index >= SHN_LORESERVE {
        return Ok(Location::SpecialSection);
    }
    let target = section(elf, u64::from(symbol.section_index))?;
    if symbol.kind == SymbolKind::ThreadLocal || target.flags & SHF_TLS != 0 {
        return Ok(Location::ThreadLocal);
    }
    if symbol.kind != SymbolKind::Object {
        return Ok(Location::NotObject);
    }
    if elf.file_type != 2 {
        return Ok(Location::RelocationRequired);
    }
    if target.flags & SHF_ALLOC == 0 {
        return Ok(Location::NotAllocated);
    }
    if symbol.size == 0 {
        return Ok(Location::UnknownSize);
    }
    let address_max = match elf.reader.class {
        Class::Elf32 => u64::from(u32::MAX),
        Class::Elf64 => u64::MAX,
    };
    let valid = symbol
        .value
        .checked_sub(target.address)
        .and_then(|offset| offset.checked_add(symbol.size))
        .is_some_and(|end| end <= target.size)
        && symbol
            .value
            .checked_add(symbol.size - 1)
            .is_some_and(|last| last <= address_max)
        && target
            .size
            .checked_sub(1)
            .and_then(|last| target.address.checked_add(last))
            .is_some_and(|last| last <= address_max);
    if valid {
        Ok(Location::StaticObject {
            address: symbol.value,
            size: symbol.size,
        })
    } else {
        Ok(Location::OutsideSection)
    }
}

/// Borrowed, deterministically ordered index of named ELF symbols.
///
/// Prefer the static table if present; otherwise use dynamic tables. This
/// avoids duplicate entries from the usual static/dynamic table combination.
/// A stripped artifact can legitimately produce an empty index.
#[derive(Debug)]
pub struct Catalog<'a> {
    symbols: Vec<Symbol<'a>>,
    table_kind: TableKind,
    byte_order: ByteOrder,
}

impl<'a> Catalog<'a> {
    /// Validates and indexes ELF32/ELF64 symbol tables with explicit limits.
    pub fn parse(bytes: &'a [u8], limits: Limits) -> Result<Self, CatalogError> {
        let elf = parse_elf(bytes)?;
        let mut table_kind = TableKind::None;
        for index in 0..elf.sh_count {
            match section(&elf, index)?.kind {
                SHT_SYMTAB => {
                    table_kind = TableKind::Static;
                    break;
                }
                SHT_DYNSYM => table_kind = TableKind::Dynamic,
                _ => {}
            }
        }
        let mut catalog = Self {
            symbols: Vec::new(),
            table_kind,
            byte_order: elf.reader.order,
        };
        let wanted = match table_kind {
            TableKind::None => return Ok(catalog),
            TableKind::Static => SHT_SYMTAB,
            TableKind::Dynamic => SHT_DYNSYM,
        };
        let mut entries_left = limits.max_entries;
        let mut names_left = limits.max_total_name_bytes;
        for index in 0..elf.sh_count {
            let table = section(&elf, index)?;
            if table.kind != wanted {
                continue;
            }
            catalog.read_table(
                &elf,
                table,
                index as u32,
                limits.max_name_bytes,
                &mut entries_left,
                &mut names_left,
            )?;
        }
        catalog
            .symbols
            .sort_unstable_by(|a, b| a.name.cmp(b.name).then(a.id.cmp(&b.id)));
        Ok(catalog)
    }

    /// The chosen symbol-table source, including stripped artifacts.
    #[must_use]
    pub const fn table_kind(&self) -> TableKind {
        self.table_kind
    }

    /// Target byte order; not the host byte order.
    #[must_use]
    pub const fn byte_order(&self) -> ByteOrder {
        self.byte_order
    }

    /// All named entries, sorted by raw name then artifact-local identity.
    #[must_use]
    pub fn symbols(&self) -> &[Symbol<'a>] {
        &self.symbols
    }

    /// All entries with an exact name in O(log n + matches).
    #[must_use]
    pub fn find(&self, name: &[u8]) -> &[Symbol<'a>] {
        let start = self.symbols.partition_point(|symbol| symbol.name < name);
        let end = self.symbols.partition_point(|symbol| symbol.name <= name);
        &self.symbols[start..end]
    }

    /// Returns only an unambiguous exact-name match.
    pub fn resolve(&self, name: &[u8]) -> Result<&Symbol<'a>, LookupError> {
        match self.find(name) {
            [] => Err(LookupError::Missing),
            [symbol] => Ok(symbol),
            matches => Err(LookupError::Ambiguous {
                count: matches.len(),
            }),
        }
    }

    fn read_table(
        &mut self,
        elf: &ElfHeader<'a>,
        table: Section,
        index: u32,
        max_name_bytes: usize,
        entries_left: &mut usize,
        names_left: &mut usize,
    ) -> Result<(), CatalogError> {
        let r = &elf.reader;
        let minimum = match r.class {
            Class::Elf32 => 16,
            Class::Elf64 => 24,
        };
        if table.entry_size < minimum || !table.size.is_multiple_of(table.entry_size) {
            return Err(CatalogError::InvalidSymbolTable);
        }
        r.range(table.offset, table.size)?;
        let count = usize::try_from(table.size / table.entry_size)
            .map_err(|_| CatalogError::LimitExceeded)?;
        if count > u32::MAX as usize {
            return Err(CatalogError::LimitExceeded);
        }
        *entries_left = entries_left
            .checked_sub(count)
            .ok_or(CatalogError::LimitExceeded)?;
        let strings = section(elf, u64::from(table.link))?;
        if strings.kind != SHT_STRTAB {
            return Err(CatalogError::InvalidStringTable);
        }
        let strings = r.range(strings.offset, strings.size)?;
        if strings.first() != Some(&0) || strings.last() != Some(&0) {
            return Err(CatalogError::InvalidStringTable);
        }
        self.symbols
            .try_reserve(count)
            .map_err(|_| CatalogError::AllocationFailed)?;
        for entry in 0..count {
            let at = table.offset + entry as u64 * table.entry_size;
            let name_offset = r.u32(at)? as usize;
            let name = strings
                .get(name_offset..)
                .ok_or(CatalogError::InvalidName)?;
            let scan_limit = max_name_bytes.min(*names_left).min(name.len());
            let name_len = name[..scan_limit]
                .iter()
                .position(|&byte| byte == 0)
                .ok_or(CatalogError::LimitExceeded)?;
            *names_left -= name_len + 1;
            if name_len == 0 {
                continue;
            }
            let (info, other, shndx, value, size) = match r.class {
                Class::Elf32 => (12, 13, 14, 4, 8),
                Class::Elf64 => (4, 5, 6, 8, 16),
            };
            let info = r.range(at + info, 1)?[0];
            let mut symbol = Symbol {
                id: EntryId {
                    table_section: index,
                    entry: entry as u32,
                },
                name: &name[..name_len],
                kind: SymbolKind::from(info & 0x0f),
                binding: info >> 4,
                visibility: r.range(at + other, 1)?[0] & 3,
                section_index: r.u16(at + shndx)?,
                value: r.word(at + value)?,
                size: r.word(at + size)?,
                location: Location::Undefined,
            };
            symbol.location = location(elf, &symbol)?;
            self.symbols.push(symbol);
        }
        Ok(())
    }
}
