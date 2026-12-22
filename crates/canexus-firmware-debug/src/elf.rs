//! Bounded ELF header, table and GNU build-ID note reader.
//!
//! A GNU build ID is an identifier supplied by a linker, not a signature or
//! proof of the complete running firmware.

use crate::ByteOrder;

const MAX_HEADERS: u64 = 65_535;
const MAX_NOTES: usize = 65_536;
/// Largest accepted GNU build-ID descriptor in bytes.
pub const MAX_BUILD_ID_BYTES: usize = 2048;

/// Failure to extract a trustworthy ELF build-ID note.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElfIdentityError {
    NotElf,
    UnsupportedClass(u8),
    UnsupportedByteOrder(u8),
    InvalidVersion,
    InvalidHeader,
    UnsupportedExtendedNumbering,
    InvalidTable,
    InvalidNote,
    LimitExceeded,
    ConflictingBuildIds,
}

#[derive(Clone, Copy)]
pub(crate) enum Class {
    Elf32,
    Elf64,
}

pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    pub(crate) order: ByteOrder,
    pub(crate) class: Class,
}

impl<'a> Reader<'a> {
    pub(crate) fn range(&self, offset: u64, size: u64) -> Result<&'a [u8], ElfIdentityError> {
        let start = usize::try_from(offset).map_err(|_| ElfIdentityError::InvalidTable)?;
        let size = usize::try_from(size).map_err(|_| ElfIdentityError::InvalidTable)?;
        self.bytes
            .get(
                start
                    ..start
                        .checked_add(size)
                        .ok_or(ElfIdentityError::InvalidTable)?,
            )
            .ok_or(ElfIdentityError::InvalidTable)
    }

    pub(crate) fn u16(&self, offset: u64) -> Result<u16, ElfIdentityError> {
        let bytes = self.range(offset, 2)?.try_into().unwrap();
        Ok(match self.order {
            ByteOrder::LittleEndian => u16::from_le_bytes(bytes),
            ByteOrder::BigEndian => u16::from_be_bytes(bytes),
        })
    }

    pub(crate) fn u32(&self, offset: u64) -> Result<u32, ElfIdentityError> {
        let bytes = self.range(offset, 4)?.try_into().unwrap();
        Ok(match self.order {
            ByteOrder::LittleEndian => u32::from_le_bytes(bytes),
            ByteOrder::BigEndian => u32::from_be_bytes(bytes),
        })
    }

    pub(crate) fn word(&self, offset: u64) -> Result<u64, ElfIdentityError> {
        match self.class {
            Class::Elf32 => self.u32(offset).map(u64::from),
            Class::Elf64 => {
                let bytes = self.range(offset, 8)?.try_into().unwrap();
                Ok(match self.order {
                    ByteOrder::LittleEndian => u64::from_le_bytes(bytes),
                    ByteOrder::BigEndian => u64::from_be_bytes(bytes),
                })
            }
        }
    }

    fn table(
        &self,
        offset: u64,
        entry_size: u64,
        count: u64,
        minimum: u64,
    ) -> Result<(), ElfIdentityError> {
        if count == 0 {
            return Ok(());
        }
        if count > MAX_HEADERS {
            return Err(ElfIdentityError::LimitExceeded);
        }
        if offset == 0 || entry_size < minimum {
            return Err(ElfIdentityError::InvalidTable);
        }
        let size = entry_size
            .checked_mul(count)
            .ok_or(ElfIdentityError::InvalidTable)?;
        self.range(offset, size)?;
        Ok(())
    }

    fn notes(
        &self,
        offset: u64,
        size: u64,
        alignment: u64,
        result: &mut Option<&'a [u8]>,
        budget: &mut usize,
    ) -> Result<(), ElfIdentityError> {
        let area = self.range(offset, size)?;
        // GNU notes use four-byte alignment; some ELF64 note areas use eight.
        let alignment = match alignment {
            0 | 1 | 2 | 4 => 4,
            8 => 8,
            _ => return Err(ElfIdentityError::InvalidNote),
        };
        let reader = Reader {
            bytes: area,
            order: self.order,
            class: self.class,
        };
        let mut cursor = 0u64;
        while cursor < size {
            *budget = budget
                .checked_sub(1)
                .ok_or(ElfIdentityError::LimitExceeded)?;
            if size - cursor < 12 {
                return Err(ElfIdentityError::InvalidNote);
            }
            let name_size = u64::from(reader.u32(cursor)?);
            let desc_size = u64::from(reader.u32(cursor + 4)?);
            let kind = reader.u32(cursor + 8)?;
            let name_start = cursor + 12;
            let name_end = name_start
                .checked_add(name_size)
                .ok_or(ElfIdentityError::InvalidNote)?;
            let desc_start = align(name_end, alignment)?;
            let desc_end = desc_start
                .checked_add(desc_size)
                .ok_or(ElfIdentityError::InvalidNote)?;
            let next = align(desc_end, alignment)?;
            if next > size {
                return Err(ElfIdentityError::InvalidNote);
            }
            let name = reader.range(name_start, name_size)?;
            if kind == 3 && name == b"GNU\0" {
                let id = reader.range(desc_start, desc_size)?;
                if id.is_empty() || id.len() > MAX_BUILD_ID_BYTES {
                    return Err(ElfIdentityError::InvalidNote);
                }
                if result.is_some_and(|previous| previous != id) {
                    return Err(ElfIdentityError::ConflictingBuildIds);
                }
                *result = Some(id);
            }
            cursor = next;
        }
        Ok(())
    }
}

fn align(value: u64, alignment: u64) -> Result<u64, ElfIdentityError> {
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or(ElfIdentityError::InvalidNote)
}

pub(crate) struct ElfHeader<'a> {
    pub(crate) reader: Reader<'a>,
    pub(crate) file_type: u16,
    ph_offset: u64,
    ph_size: u64,
    ph_count: u64,
    pub(crate) sh_offset: u64,
    pub(crate) sh_size: u64,
    pub(crate) sh_count: u64,
}

pub(crate) fn parse_elf(bytes: &[u8]) -> Result<ElfHeader<'_>, ElfIdentityError> {
    if !bytes.starts_with(b"\x7fELF") {
        return Err(ElfIdentityError::NotElf);
    }
    let ident = bytes.get(..16).ok_or(ElfIdentityError::InvalidHeader)?;
    let class = match ident[4] {
        1 => Class::Elf32,
        2 => Class::Elf64,
        value => return Err(ElfIdentityError::UnsupportedClass(value)),
    };
    let order = match ident[5] {
        1 => ByteOrder::LittleEndian,
        2 => ByteOrder::BigEndian,
        value => return Err(ElfIdentityError::UnsupportedByteOrder(value)),
    };
    if ident[6] != 1 {
        return Err(ElfIdentityError::InvalidVersion);
    }
    let reader = Reader {
        bytes,
        order,
        class,
    };
    let (header, ph_offset, sh_offset, ph_size, sh_size, ph_min, sh_min) = match class {
        Class::Elf32 => (52, 28, 32, 42, 46, 32, 40),
        Class::Elf64 => (64, 32, 40, 54, 58, 56, 64),
    };
    if bytes.len() < header || usize::from(reader.u16(ph_size - 2)?) != header {
        return Err(ElfIdentityError::InvalidHeader);
    }
    if reader.u32(20)? != 1 {
        return Err(ElfIdentityError::InvalidVersion);
    }
    let ph_offset = reader.word(ph_offset)?;
    let sh_offset = reader.word(sh_offset)?;
    let ph_size = u64::from(reader.u16(ph_size)?);
    let sh_size = u64::from(reader.u16(sh_size)?);
    let (ph_count, sh_count) = match class {
        Class::Elf32 => (reader.u16(44)?, reader.u16(48)?),
        Class::Elf64 => (reader.u16(56)?, reader.u16(60)?),
    };
    if ph_count == u16::MAX || (sh_count == 0 && sh_offset != 0) {
        return Err(ElfIdentityError::UnsupportedExtendedNumbering);
    }
    let ph_count = u64::from(ph_count);
    let sh_count = u64::from(sh_count);
    reader.table(ph_offset, ph_size, ph_count, ph_min)?;
    reader.table(sh_offset, sh_size, sh_count, sh_min)?;
    Ok(ElfHeader {
        file_type: reader.u16(16)?,
        reader,
        ph_offset,
        ph_size,
        ph_count,
        sh_offset,
        sh_size,
        sh_count,
    })
}

/// Extracts the GNU build-ID bytes from ELF32/ELF64 section or program notes.
///
/// Both byte orders are supported. Identical duplicate notes are accepted;
/// contradictory notes, truncated tables and extended table numbering are
/// rejected explicitly. No file I/O, allocation, section-name lookup or DWARF
/// parsing is performed. A valid ELF without a GNU build ID returns `None`.
pub fn elf_build_id(bytes: &[u8]) -> Result<Option<&[u8]>, ElfIdentityError> {
    let ElfHeader {
        reader,
        ph_offset,
        ph_size,
        ph_count,
        sh_offset,
        sh_size,
        sh_count,
        ..
    } = parse_elf(bytes)?;
    let class = reader.class;
    let mut result = None;
    let mut budget = MAX_NOTES;
    for index in 0..ph_count {
        let entry = ph_offset + index * ph_size;
        if reader.u32(entry)? == 4 {
            let (offset, size, alignment) = match class {
                Class::Elf32 => (4, 16, 28),
                Class::Elf64 => (8, 32, 48),
            };
            reader.notes(
                reader.word(entry + offset)?,
                reader.word(entry + size)?,
                reader.word(entry + alignment)?,
                &mut result,
                &mut budget,
            )?;
        }
    }
    for index in 0..sh_count {
        let entry = sh_offset + index * sh_size;
        if reader.u32(entry + 4)? == 7 {
            let (offset, size, alignment) = match class {
                Class::Elf32 => (16, 20, 32),
                Class::Elf64 => (24, 32, 48),
            };
            reader.notes(
                reader.word(entry + offset)?,
                reader.word(entry + size)?,
                reader.word(entry + alignment)?,
                &mut result,
                &mut budget,
            )?;
        }
    }
    Ok(result)
}

/// Address ranges `(start, length)` of the writable memory (RAM) the ELF
/// allocates, ascending and with touching ranges joined.
///
/// Uses the sections with `SHF_ALLOC` and `SHF_WRITE`, or the writable
/// `PT_LOAD` segments of an ELF without section headers. Thread-local
/// templates have no fixed address and are left out.
pub fn elf_writable_ranges(bytes: &[u8]) -> Result<Vec<(u64, u64)>, ElfIdentityError> {
    const PT_LOAD: u32 = 1;
    const PF_W: u32 = 2;
    const SHF_WRITE_ALLOC: u64 = 3;
    const SHF_TLS: u64 = 0x400;
    let ElfHeader {
        reader,
        ph_offset,
        ph_size,
        ph_count,
        sh_offset,
        sh_size,
        sh_count,
        ..
    } = parse_elf(bytes)?;
    let mut ranges = Vec::new();
    if sh_count > 0 {
        let (flags_at, addr_at, size_at) = match reader.class {
            Class::Elf32 => (8, 12, 20),
            Class::Elf64 => (8, 16, 32),
        };
        for index in 0..sh_count {
            let entry = sh_offset + index * sh_size;
            let flags = reader.word(entry + flags_at)?;
            if flags & SHF_WRITE_ALLOC == SHF_WRITE_ALLOC && flags & SHF_TLS == 0 {
                ranges.push((reader.word(entry + addr_at)?, reader.word(entry + size_at)?));
            }
        }
    } else {
        let (vaddr_at, memsz_at, flags_at) = match reader.class {
            Class::Elf32 => (8, 20, 24),
            Class::Elf64 => (16, 40, 4),
        };
        for index in 0..ph_count {
            let entry = ph_offset + index * ph_size;
            if reader.u32(entry)? == PT_LOAD && reader.u32(entry + flags_at)? & PF_W != 0 {
                ranges.push((
                    reader.word(entry + vaddr_at)?,
                    reader.word(entry + memsz_at)?,
                ));
            }
        }
    }
    ranges.retain(|(_, length)| *length > 0);
    ranges.sort_unstable();
    let mut joined: Vec<(u64, u64)> = Vec::new();
    for (start, length) in ranges {
        let end = start
            .checked_add(length)
            .ok_or(ElfIdentityError::InvalidTable)?;
        match joined.last_mut() {
            Some((first, size)) if start <= *first + *size => *size = (*size).max(end - *first),
            _ => joined.push((start, length)),
        }
    }
    Ok(joined)
}

/// Returns the file bytes of read-only, initialized memory at the runtime
/// (virtual) address `address`, for example an EPK string in flash.
///
/// When the ELF has section headers, the range must lie inside one
/// `SHT_PROGBITS` section with `SHF_ALLOC` set and `SHF_WRITE` clear. This is
/// the reliable criterion: TriCore linkers (HighTec, Tasking) often merge
/// flash constants into `PT_LOAD` segments flagged RW or RWE. Without
/// section headers, one `PT_LOAD` segment without `PF_W` must contain the
/// range in its file image. Writable memory is never consulted: its file
/// content is only an initial value, not what a running ECU holds.
///
/// `Ok(None)` means no such section (or segment) contains the whole range.
pub fn elf_read_only_bytes(
    bytes: &[u8],
    address: u64,
    length: usize,
) -> Result<Option<&[u8]>, ElfIdentityError> {
    const PT_LOAD: u32 = 1;
    const PF_W: u32 = 2;
    const SHT_PROGBITS: u32 = 1;
    const SHF_WRITE: u64 = 1;
    const SHF_ALLOC: u64 = 2;
    let ElfHeader {
        reader,
        ph_offset,
        ph_size,
        ph_count,
        sh_offset,
        sh_size,
        sh_count,
        ..
    } = parse_elf(bytes)?;
    let length = u64::try_from(length).map_err(|_| ElfIdentityError::InvalidTable)?;
    if length == 0 {
        return Ok(None);
    }
    let end = address
        .checked_add(length)
        .ok_or(ElfIdentityError::InvalidTable)?;
    let inside = |offset: u64, base: u64, size: u64| -> Result<Option<u64>, ElfIdentityError> {
        let limit = base
            .checked_add(size)
            .ok_or(ElfIdentityError::InvalidTable)?;
        if address >= base && end <= limit {
            return offset
                .checked_add(address - base)
                .map(Some)
                .ok_or(ElfIdentityError::InvalidTable);
        }
        Ok(None)
    };
    if sh_count > 0 {
        // (flags, addr, offset, size) field offsets per class.
        let (flags_at, addr_at, offset_at, size_at) = match reader.class {
            Class::Elf32 => (8, 12, 16, 20),
            Class::Elf64 => (8, 16, 24, 32),
        };
        for index in 0..sh_count {
            let entry = sh_offset + index * sh_size;
            let flags = reader.word(entry + flags_at)?;
            if reader.u32(entry + 4)? != SHT_PROGBITS
                || flags & SHF_ALLOC == 0
                || flags & SHF_WRITE != 0
            {
                continue;
            }
            if let Some(start) = inside(
                reader.word(entry + offset_at)?,
                reader.word(entry + addr_at)?,
                reader.word(entry + size_at)?,
            )? {
                return reader.range(start, length).map(Some);
            }
        }
        return Ok(None);
    }
    // (offset, vaddr, filesz, flags) field offsets per class.
    let (offset_at, vaddr_at, filesz_at, flags_at) = match reader.class {
        Class::Elf32 => (4, 8, 16, 24),
        Class::Elf64 => (8, 16, 32, 4),
    };
    for index in 0..ph_count {
        let entry = ph_offset + index * ph_size;
        if reader.u32(entry)? != PT_LOAD || reader.u32(entry + flags_at)? & PF_W != 0 {
            continue;
        }
        if let Some(start) = inside(
            reader.word(entry + offset_at)?,
            reader.word(entry + vaddr_at)?,
            reader.word(entry + filesz_at)?,
        )? {
            return reader.range(start, length).map(Some);
        }
    }
    Ok(None)
}
